//! `timberfs append`: the FUSE-less write path — read stdin, write chunks
//! straight into the backing store (svlogd/s6-log style):
//!
//! ```text
//! myapp 2>&1 | timberfs append logs-backing/app.log
//! ```
//!
//! Locking: a SHARED lock on the backing directory (appenders coexist with
//! each other and with offline rotation of other files, but never with a
//! mount) plus an EXCLUSIVE per-file lock (one writer per log). Data is
//! flushed into chunks by the same size/age rules as the mount; EOF,
//! SIGTERM or SIGINT flush and sync everything before exit.
//!
//! Retention: --retain (max age) and --retain-size (compressed-size
//! budget) continuously drop the oldest chunks, checked every second, at
//! startup, and once more at shutdown. See Store::enforce_retention for
//! the hysteresis rules.

use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{bail, Context};

use crate::note::Notice;
use crate::query::fmt_ms;
use crate::store::{self, Config, Store};
pub use crate::writer::LivePolicy;
use crate::writer::{Declarations, Existing, IndexJob, Options, Reason, Tick, Writer};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// True once SIGTERM/SIGINT has been received — a graceful-stop request.
/// The records sink (a long-lived streaming appender) polls this from its
/// maintenance thread to flush before the process goes.
pub fn stopping() -> bool {
    STOP.load(Ordering::Relaxed)
}

/// Ask this process to wind down as if SIGTERM had arrived, for a process
/// holding SEVERAL writers that must all flush: the file intake's binary
/// watch trips this instead of exiting, where a single-store writer can
/// flush its own store and call `exit` because there is no other.
pub fn request_stop() {
    STOP.store(true, Ordering::Relaxed);
}

/// SIGTERM/SIGINT set the stop flag; installed WITHOUT SA_RESTART so a
/// blocking stdin read returns EINTR and the main loop notices promptly.
pub fn install_signal_handlers() {
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
        libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
    }
}

/// "30d", "12h", "45m", "90s", "2w", or bare seconds; fractions allowed.
pub fn parse_duration_ms(s: &str) -> anyhow::Result<u64> {
    let t = s.trim();
    let (num, mult_ms) = if let Some(r) = t.strip_suffix(['w', 'W']) {
        (r, 7.0 * 86_400_000.0)
    } else if let Some(r) = t.strip_suffix(['d', 'D']) {
        (r, 86_400_000.0)
    } else if let Some(r) = t.strip_suffix(['h', 'H']) {
        (r, 3_600_000.0)
    } else if let Some(r) = t.strip_suffix(['m', 'M']) {
        (r, 60_000.0)
    } else if let Some(r) = t.strip_suffix(['s', 'S']) {
        (r, 1_000.0)
    } else {
        (t, 1_000.0)
    };
    let v: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("unrecognized duration {s:?} (try 30d, 12h, 45m, 90s)"))?;
    if !v.is_finite() || v < 0.0 {
        bail!("duration {s:?} out of range");
    }
    Ok((v * mult_ms) as u64)
}

/// "200G", "512M", "1T", "64K" (powers of 1024; optional B/iB suffix), or
/// bare bytes; fractions allowed.
pub fn parse_size_bytes(s: &str) -> anyhow::Result<u64> {
    let mut t = s.trim().to_ascii_uppercase();
    if let Some(r) = t.strip_suffix('B') {
        t = r.to_string();
    }
    if let Some(r) = t.strip_suffix('I') {
        t = r.to_string();
    }
    let (num, mult) = if let Some(r) = t.strip_suffix('K') {
        (r.to_string(), 1u64 << 10)
    } else if let Some(r) = t.strip_suffix('M') {
        (r.to_string(), 1u64 << 20)
    } else if let Some(r) = t.strip_suffix('G') {
        (r.to_string(), 1u64 << 30)
    } else if let Some(r) = t.strip_suffix('T') {
        (r.to_string(), 1u64 << 40)
    } else {
        (t, 1)
    };
    let v: f64 = num
        .trim()
        .parse()
        .with_context(|| format!("unrecognized size {s:?} (try 200G, 512M, 64K)"))?;
    if !v.is_finite() || v < 0.0 {
        bail!("size {s:?} out of range");
    }
    Ok((v * mult as f64) as u64)
}

/// Flushed chunks of one store; 0 if it is gone (it never is here — the
/// appender owns it for the whole run).
fn chunk_count(store: &Mutex<Store>, name: &str) -> usize {
    store
        .lock()
        .unwrap()
        .files
        .get(name)
        .map(|f| f.chunks.len())
        .unwrap_or(0)
}

/// Extend the token index if this store declares one. Best-effort: the
/// grain is derived, a chunk it doesn't cover is simply scanned, so a
/// failure here must never fail the append.
fn extend_declared_grain(dir: &Path, name: &str) {
    if crate::bark::index_declared(dir, name) {
        if let Err(e) = crate::grain::extend_grain(dir, name) {
            eprintln!("timberfs: {name}: grain extend failed: {e}");
        }
    }
}

/// One store's retention tick. `fields` and `interest` carry the third
/// axis — what a follower's selection is matched against, and the
/// registry it is read from; a caller with no registry to consult passes
/// a default `TickInterest`, which reads nothing and contributes nothing.
pub fn run_retention(
    store: &Mutex<Store>,
    name: &str,
    policy: crate::bark::Retention,
    fields: &serde_json::Map<String, serde_json::Value>,
    interest: &mut crate::follower::TickInterest,
) {
    if !policy.is_some() {
        return;
    }
    // Read before the drop, from the same lock the drop takes: the floor
    // has to be a statement about the store as it is now.
    let next_seq = store.lock().unwrap().next_seq(name).unwrap_or(0);
    let held = interest.floor(&policy, fields, next_seq);
    let result = store.lock().unwrap().enforce_retention(
        name,
        policy.max_age_ms,
        policy.max_comp_bytes,
        held.floor,
    );
    match result {
        Ok(Some(stats)) => {
            report_dropped(name, &stats);
            // The one thing that is owed rather than nice: when the budget
            // overrode a retaining follower, exactly what it cost.
            if let Some(record) = crate::follower::override_record(name, &policy, &stats, &held) {
                eprintln!("{record}");
            }
        }
        Ok(None) => {}
        Err(e) => {
            store::exit_if_broken(&e);
            eprintln!("timberfs: {name}: retention failed: {e}");
        }
    }
}

/// The once-a-second housekeeping a long-lived single-store writer owes:
/// age-based chunk flushing (same as the mount), the retention check with
/// the policy re-read each time, keeping a declared grain current, and a
/// clean exit when this binary is replaced on disk. Shared by the appender
/// and by `import --follow`, which differ only in where their bytes come
/// from.
pub fn spawn_maintenance(
    store: Arc<Mutex<Store>>,
    dir: PathBuf,
    name: String,
    policy: Arc<Mutex<LivePolicy>>,
    exit_on_upgrade: bool,
) {
    let watch = if exit_on_upgrade {
        crate::store::BinaryWatch::current()
    } else {
        None
    };
    let mut indexed_chunks = chunk_count(&store, &name);
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(1000));
        // Binary upgraded on disk: flush and exit for a clean re-exec
        // (the supervisor restarts us on the new one).
        if watch.as_ref().is_some_and(|w| w.changed()) {
            crate::store::report(store.lock().unwrap().flush_all());
            // Index what we flushed before the re-exec, off the lock:
            // a full rebuild here would otherwise delay shutdown past
            // systemd's stop timeout.
            extend_declared_grain(&dir, &name);
            std::process::exit(crate::store::EXIT_BINARY_UPGRADED);
        }
        crate::store::report(store.lock().unwrap().flush_aged());
        crate::store::report(store.lock().unwrap().sap_sync_all());
        let (p, reparsed, fields) = {
            let mut pol = policy.lock().unwrap();
            (pol.refresh(), pol.reparsed, pol.fields.clone())
        };
        // `set wal=true|false` on a live store, applied within a second
        // like retention — only when the manifest actually changed, so a
        // steady state stays one stat per tick.
        if reparsed {
            crate::store::report(store.lock().unwrap().sync_wal_declarations());
        }
        // One TickInterest per tick: it reads the registry at most once,
        // and only if the policy actually declares the axis.
        run_retention(
            &store,
            &name,
            p,
            &fields,
            &mut crate::follower::TickInterest::default(),
        );
        // Keep the declared index current while streaming, exactly as
        // the records sink and the network intakes do: extend whenever
        // the flushed-chunk set changed (a flush added chunks, or
        // retention dropped some and deleted the grain). Deliberately
        // NOT holding the store lock — extend_grain reads only
        // committed, immutable chunks and is the sole writer of the
        // grain, so it cannot race the append thread, which only
        // appends new chunks and never touches the grain.
        let cur = chunk_count(&store, &name);
        if cur != indexed_chunks && crate::bark::index_declared(&dir, &name) {
            match crate::grain::extend_grain(&dir, &name) {
                Ok(()) => indexed_chunks = cur,
                Err(e) => eprintln!("timberfs: {name}: background grain extend failed: {e}"),
            }
        }
    });
}

/// Take a log's writer lock, waiting out a departing writer for up to
/// `wait_secs` (see `store::lock_file_exclusive_waiting`).
pub fn take_writer_lock(
    dir: &Path,
    name: &str,
    wait_secs: f64,
) -> anyhow::Result<Option<std::fs::File>> {
    let wait = Duration::from_millis((wait_secs.max(0.0) * 1000.0) as u64);
    if wait.is_zero() {
        Ok(store::lock_file_exclusive(dir, name)?)
    } else {
        Ok(store::lock_file_exclusive_waiting(
            dir, name, wait, stopping,
        )?)
    }
}

/// The message for a lock we could not get.
pub fn writer_conflict(dir: &Path, name: &str, wait_secs: f64) -> String {
    crate::writer::busy_message(
        name,
        store::describe_file_writer(dir, name).as_deref(),
        Duration::from_secs_f64(wait_secs.max(0.0)),
    )
}

fn say(notices: Vec<Notice>) {
    for n in notices {
        crate::note::emit(n.level, format_args!("{}", n.message));
    }
}

/// Print what a [`Writer`] reports, exiting on a store that needs a reopen.
fn report_tick(name: &str, tick: Tick) {
    say(tick.notices);
    for e in tick.errors {
        store::exit_if_broken(&e.error);
        eprintln!("{e}");
    }
    if let Some(retained) = tick.retention {
        report_dropped(name, &retained.stats);
        if let Some(record) = retained.override_record {
            eprintln!("{record}");
        }
    }
}

fn report_dropped(name: &str, stats: &store::RotateStats) {
    eprintln!(
        "timberfs: {name}: retention dropped {} chunk(s), {} compressed bytes, written {} .. {}",
        stats.chunks_moved,
        stats.comp_bytes,
        fmt_ms(stats.first_write_ms),
        fmt_ms(stats.last_write_ms)
    );
}

fn run_index_job(name: &str, job: Option<IndexJob>, failed: &str) {
    if let Some(job) = job {
        let (result, notices) = job.run();
        say(notices);
        if let Err(e) = result {
            eprintln!("timberfs: {name}: {failed}: {e}");
        }
    }
}

/// Flush, then index what was flushed with the writer unlocked: a full
/// rebuild under the lock could delay shutdown past systemd's stop timeout.
fn flush_and_index(writer: &Mutex<Option<Writer>>, name: &str) {
    let job = match writer.lock().unwrap().as_mut() {
        Some(w) => {
            report_tick(name, w.flush());
            w.index_job()
        }
        None => None,
    };
    run_index_job(name, job, "grain extend failed");
}

/// The appender's once-a-second thread: the writer's tick, and a clean
/// exit when this binary is replaced on disk. Ends when the writer has
/// been closed.
fn keep_writer(writer: Arc<Mutex<Option<Writer>>>, name: String, exit_on_upgrade: bool) {
    let watch = if exit_on_upgrade {
        crate::store::BinaryWatch::current()
    } else {
        None
    };
    thread::spawn(move || loop {
        thread::sleep(Duration::from_millis(1000));
        if watch.as_ref().is_some_and(|w| w.changed()) {
            flush_and_index(&writer, &name);
            std::process::exit(crate::store::EXIT_BINARY_UPGRADED);
        }
        let Some(mut tick) = writer.lock().unwrap().as_mut().map(Writer::tick) else {
            return;
        };
        let job = tick.index.take();
        report_tick(&name, tick);
        run_index_job(&name, job, "background grain extend failed");
    });
}

#[allow(clippy::too_many_arguments)]
pub fn cmd_append(
    target: &Path,
    cfg: Config,
    wal: bool,
    retain: Option<&str>,
    retain_size: Option<&str>,
    exit_on_upgrade: bool,
    wait_for_writer: f64,
) -> anyhow::Result<()> {
    let options = Options {
        chunk_size: cfg.chunk_size,
        level: cfg.level,
        flush_age: Duration::from_millis(cfg.flush_age_ms),
        wait_for_writer: Duration::from_millis((wait_for_writer.max(0.0) * 1000.0) as u64),
        cancelled: stopping,
        holder: "appender".to_string(),
        // The flags declare: they are properties of the log, and this run
        // reads them from the manifest like every writer.
        existing: Existing::Overwrite,
    };
    let declare = Declarations {
        wal,
        retain: retain.map(str::to_string),
        retain_size: retain_size.map(str::to_string),
        ..Declarations::default()
    };
    let mut writer = match Writer::open(target, &options, &declare) {
        Ok(w) => w,
        Err(e) => {
            say(e.notices);
            match e.reason {
                Reason::Invalid(why) => return Err(why),
                other => bail!("{other}"),
            }
        }
    };
    let dir = writer.dir().to_path_buf();
    let name = writer.name().to_string();

    // Catch up on retention from before this run, then keep enforcing.
    report_tick(&name, writer.tick());

    let writer = Arc::new(Mutex::new(Some(writer)));
    keep_writer(Arc::clone(&writer), name.clone(), exit_on_upgrade);

    install_signal_handlers();
    eprintln!(
        "timberfs: appending stdin to {}/{} (chunk {} B, zstd -{}, flush age {} ms)",
        dir.display(),
        name,
        cfg.chunk_size,
        cfg.level,
        cfg.flush_age_ms
    );

    let mut stdin = io::stdin().lock();
    let mut buf = vec![0u8; 64 * 1024];
    let mut total: u64 = 0;
    let mut interrupted = false;
    loop {
        if STOP.load(Ordering::Relaxed) {
            interrupted = true;
            break;
        }
        match stdin.read(&mut buf) {
            Ok(0) => {
                break;
            }
            Ok(n) => {
                let mut held = writer.lock().unwrap();
                let w = held.as_mut().expect("closed only after this loop");
                w.append_bytes(store::now_ms(), &buf[..n])?;
                // One read(2) from the producer is one batch: make it
                // visible to a live tail now instead of at the next tick
                // (the tick's wal sync reports any failure here).
                let _ = w.publish();
                say(w.take_notices());
                total += n as u64;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {
                continue;
            }
            Err(e) => {
                flush_and_index(&writer, &name);
                return Err(e.into());
            }
        }
    }

    if let Some(w) = writer.lock().unwrap().take() {
        report_tick(&name, w.close());
    }
    eprintln!(
        "timberfs: appended {} bytes to {} ({})",
        total,
        name,
        if interrupted {
            "stopped by signal, flushed"
        } else {
            "end of input"
        }
    );
    Ok(())
}
