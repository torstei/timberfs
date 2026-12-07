//! One writer per store, for a program that writes logs without the CLI.
//!
//! A [`Writer`] holds one store's locks and does what a correct writer owes
//! it: declarations, age flushing, wal sync, manifest re-reads, retention
//! and grain upkeep. It starts no threads, installs no signal handlers and
//! prints nothing; the caller runs [`Writer::tick`] about once a second and
//! reports what comes back.
//!
//! ```no_run
//! use std::path::Path;
//! use timberfs_core::writer::{Declarations, Options, Writer};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut w = Writer::open(
//!     Path::new("/var/log/mine/app.log"),
//!     &Options::default(),
//!     &Declarations::default(),
//! )?;
//! w.append(1_700_000_000_000, b"2023-11-14T22:13:20Z started\n")?;
//! w.publish()?;
//! let tick = w.tick();
//! if let Some(job) = tick.index {
//!     job.run();
//! }
//! let _last = w.close();
//! # Ok(())
//! # }
//! ```

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::Duration;

use anyhow::bail;
use serde_json::{Map, Value};

use crate::note::{capture, Notice};
use crate::store::{self, Config, FileError, RotateStats, Store};

#[derive(Debug, Clone)]
pub struct Options {
    /// Uncompressed size at which a chunk is flushed. Memory grows with
    /// this times the number of open stores.
    pub chunk_size: usize,
    /// zstd compression level.
    pub level: i32,
    /// Age at which [`Writer::tick`] flushes a partial chunk.
    pub flush_age: Duration,
    /// How long to wait for a departing writer to release the store.
    pub wait_for_writer: Duration,
    /// Asked during that wait; true gives up.
    pub cancelled: fn() -> bool,
    /// What the lock file calls this writer, for whoever finds it held.
    pub holder: String,
    pub existing: Existing,
}

impl Default for Options {
    fn default() -> Options {
        Options {
            chunk_size: 256 * 1024,
            level: 3,
            flush_age: Duration::from_secs(5),
            wait_for_writer: Duration::ZERO,
            cancelled: || false,
            holder: "writer".to_string(),
            existing: Existing::Keep,
        }
    }
}

/// What [`Declarations`] do to a store that already exists.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Existing {
    /// It keeps what it declares.
    Keep,
    /// What is given replaces what it declares; the rest stays.
    Overwrite,
}

/// Properties for the store's manifest.
#[derive(Debug, Clone, Default)]
pub struct Declarations {
    pub wal: bool,
    pub index: bool,
    /// An age such as `30d`.
    pub retain: Option<String>,
    /// A compressed size such as `2G`.
    pub retain_size: Option<String>,
    /// How readers find entry boundaries and times in the bytes.
    pub timestamp: Option<TimestampRule>,
    pub properties: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub struct TimestampRule {
    /// One capture group around the timestamp.
    pub regex: String,
    /// A chrono format string for what it captures.
    pub format: String,
    pub utc: bool,
}

impl Declarations {
    /// The manifest members these make, validated.
    fn to_map(&self) -> anyhow::Result<Map<String, Value>> {
        let mut map = Map::new();
        for (k, v) in &self.properties {
            map.insert(k.clone(), crate::bark::setting(k, v)?);
        }
        if self.wal {
            map.insert("wal".into(), Value::Bool(true));
        }
        if self.index {
            map.insert("index".into(), Value::Bool(true));
        }
        for (k, v) in [("retain", &self.retain), ("retain_size", &self.retain_size)] {
            if let Some(v) = v {
                map.insert(k.into(), crate::bark::setting(k, v)?);
            }
        }
        if let Some(rule) = &self.timestamp {
            for (k, v) in [
                ("timestamp_regex", &rule.regex),
                ("timestamp_format", &rule.format),
            ] {
                map.insert(k.into(), crate::bark::setting(k, v)?);
            }
            map.insert("timestamp_utc".into(), Value::Bool(rule.utc));
        }
        if map.contains_key("timestamp_regex") != map.contains_key("timestamp_format") {
            bail!("timestamp_regex and timestamp_format go together");
        }
        Ok(map)
    }
}

#[derive(Debug)]
pub struct OpenError {
    pub reason: Reason,
    /// What was said on the way to failing.
    pub notices: Vec<Notice>,
}

#[derive(Debug)]
pub enum Reason {
    /// Another writer or a rotation holds the store.
    Busy {
        name: String,
        holder: Option<String>,
        waited: Duration,
    },
    /// A mount serves the directory.
    Mounted {
        dir: PathBuf,
        mountpoint: Option<PathBuf>,
    },
    /// The path or the declarations cannot be used.
    Invalid(anyhow::Error),
    Io(io::Error),
}

impl std::fmt::Display for Reason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Reason::Busy {
                name,
                holder,
                waited,
            } => f.write_str(&busy_message(name, holder.as_deref(), *waited)),
            Reason::Mounted { dir, mountpoint } => {
                let on = mountpoint
                    .as_ref()
                    .map(|m| format!(" (mounted on {})", m.display()))
                    .unwrap_or_default();
                write!(
                    f,
                    "backing directory {} is served by a timberfs mount{on}; \
                     write through the mount instead, or unmount first",
                    dir.display()
                )
            }
            Reason::Invalid(why) => write!(f, "{why:#}"),
            Reason::Io(e) => e.fmt(f),
        }
    }
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.reason.fmt(f)
    }
}

impl std::error::Error for OpenError {}

/// Why a store's writer lock could not be had. Names the holder if it
/// recorded itself, and says how long was waited, so a handoff that is
/// stuck reads differently from two writers started by mistake.
#[doc(hidden)]
pub fn busy_message(name: &str, holder: Option<&str>, waited: Duration) -> String {
    let waited = match waited.as_secs_f64() {
        s if s <= 0.0 => String::new(),
        s => format!(" — still held after waiting {s}s"),
    };
    match holder {
        Some(who) => format!(
            "{name} already has a writer: {who}{waited}; one writer per log, \
             so that one must exit before this one can take over"
        ),
        None => format!(
            "{name} already has a writer (another timberfs writer or a \
             rotation){waited}"
        ),
    }
}

/// What a retention pass dropped.
#[derive(Debug)]
pub struct Retained {
    pub stats: RotateStats,
    /// Set when the size budget dropped chunks a retaining follower had
    /// not read.
    pub override_record: Option<String>,
}

/// What happened, for the caller to report.
#[derive(Debug, Default)]
#[must_use]
pub struct Tick {
    pub retention: Option<Retained>,
    pub notices: Vec<Notice>,
    /// [`store::is_broken`] on one of these means: drop this writer and
    /// open the store again.
    pub errors: Vec<FileError>,
    /// The token index is behind. See [`IndexJob`].
    pub index: Option<IndexJob>,
}

/// Brings a store's token index up to date. It does not borrow the
/// [`Writer`], so appends continue while it runs. Retention waits for it,
/// and so does [`Writer::close`].
#[derive(Debug)]
pub struct IndexJob {
    dir: PathBuf,
    name: String,
    chunks: usize,
    indexed: Arc<AtomicUsize>,
    busy: Arc<Mutex<()>>,
}

impl IndexJob {
    /// A failure loses nothing: a chunk the index does not cover is
    /// scanned, and the job is offered again.
    pub fn run(self) -> (anyhow::Result<()>, Vec<Notice>) {
        let _busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let (result, notices) = capture(|| crate::grain::extend_grain(&self.dir, &self.name));
        if result.is_ok() {
            self.indexed.store(self.chunks, Ordering::Relaxed);
        }
        (result, notices)
    }
}

/// The store's retention policy, re-read when the manifest changes, so
/// `timberfs set` takes effect on a live writer. A manifest that stops
/// parsing keeps the last good policy with one warning.
pub struct LivePolicy {
    pub dir: PathBuf,
    pub name: String,
    pub last: crate::bark::Retention,
    /// What this store's followers are matched against, re-derived with
    /// the policy.
    pub fields: Map<String, Value>,
    pub warned: bool,
    /// (mtime, len) of the manifest at the last parse.
    pub stamp: Option<(Option<std::time::SystemTime>, u64)>,
    /// Set by `refresh` when the manifest was re-read: the cue to apply
    /// the other declared properties too.
    pub reparsed: bool,
}

impl LivePolicy {
    pub fn new(dir: &Path, name: &str) -> LivePolicy {
        LivePolicy {
            dir: dir.to_path_buf(),
            name: name.to_string(),
            last: crate::bark::Retention::default(),
            fields: Default::default(),
            warned: false,
            stamp: None,
            reparsed: false,
        }
    }

    pub fn refresh(&mut self) -> crate::bark::Retention {
        let cur = fs::metadata(crate::format::bark_path(&self.dir, &self.name))
            .ok()
            .map(|m| (m.modified().ok(), m.len()));
        self.reparsed = false;
        if cur == self.stamp {
            return self.last;
        }
        self.stamp = cur;
        self.reparsed = true;
        self.fields = crate::registry::subject_of(&self.dir, &self.name);
        match crate::bark::declared_retention(&self.dir, &self.name) {
            Ok(p) => {
                self.warned = false;
                self.last = p;
                p
            }
            Err(e) => {
                if !self.warned {
                    crate::warning!(
                        "timberfs: {}: manifest unreadable ({e}); keeping the previous \
                         retention policy (fix it with `timberfs set`)",
                        self.name
                    );
                    self.warned = true;
                }
                self.last
            }
        }
    }
}

/// One store. Holds its locks until dropped. Dropping without
/// [`Writer::close`] loses what is buffered, unless the store declares
/// `wal`.
pub struct Writer {
    // Declared before the locks, so it is closed before they are released.
    store: Store,
    name: String,
    policy: LivePolicy,
    notices: Vec<Notice>,
    indexed: Arc<AtomicUsize>,
    indexing: Arc<Mutex<()>>,
    _file_lock: File,
    _dir_lock: File,
}

impl Writer {
    /// Open the store at `path`, creating it if it is not there.
    pub fn open(
        path: &Path,
        options: &Options,
        declare: &Declarations,
    ) -> Result<Writer, OpenError> {
        let (opened, notices) = capture(|| Writer::open_captured(path, options, declare));
        match opened {
            Ok(mut writer) => {
                writer.notices = notices;
                Ok(writer)
            }
            Err(reason) => Err(OpenError { reason, notices }),
        }
    }

    fn open_captured(
        path: &Path,
        options: &Options,
        declare: &Declarations,
    ) -> Result<Writer, Reason> {
        let declared = declare.to_map().map_err(Reason::Invalid)?;
        if crate::paths::is_bundle(path) {
            return Err(Reason::Invalid(anyhow::anyhow!(
                "{} is a .timber transfer bundle — bundles are read-only \
                 (query/index/export work directly on them); import it into a \
                 log to write",
                path.display()
            )));
        }
        crate::paths::ensure_dest_is_not_plain_file(path, "append").map_err(Reason::Invalid)?;
        let (dir, name) = crate::paths::resolve_backing(path).map_err(Reason::Invalid)?;
        fs::create_dir_all(&dir).map_err(|e| {
            Reason::Io(io::Error::new(
                e.kind(),
                format!("creating backing directory {}: {e}", dir.display()),
            ))
        })?;

        let Some(dir_lock) = store::lock_backing_shared(&dir).map_err(Reason::Io)? else {
            return Err(Reason::Mounted {
                mountpoint: store::read_lock_mountpoint(&dir),
                dir,
            });
        };
        let wait = options.wait_for_writer;
        let file_lock = if wait.is_zero() {
            store::lock_file_exclusive(&dir, &name)
        } else {
            store::lock_file_exclusive_waiting(&dir, &name, wait, options.cancelled)
        }
        .map_err(Reason::Io)?;
        let Some(file_lock) = file_lock else {
            return Err(Reason::Busy {
                holder: store::describe_file_writer(&dir, &name),
                name,
                waited: wait,
            });
        };
        store::write_lock_info(
            &file_lock,
            &format!("{} pid={}\n", options.holder, std::process::id()),
        )
        .map_err(Reason::Io)?;

        // Before the store is opened: opening reads the manifest to decide
        // about the wal.
        let brand_new = !crate::format::rings_path(&dir, &name).exists();
        if !declared.is_empty() && (brand_new || options.existing == Existing::Overwrite) {
            let held = crate::bark::load(&dir, &name).unwrap_or_default();
            let mut map = held.clone();
            map.extend(declared);
            if brand_new {
                crate::bark::retention_from_map(&map).map_err(Reason::Invalid)?;
            }
            if map != held {
                crate::bark::save(&dir, &name, &map).map_err(Reason::Invalid)?;
            }
        }

        let mut store = Store {
            dir: dir.clone(),
            cfg: Config {
                chunk_size: options.chunk_size.max(1),
                level: options.level,
                flush_age_ms: options.flush_age.as_millis() as u64,
            },
            files: BTreeMap::new(),
        };
        store.create(&name).map_err(Reason::Io)?;
        let indexed = Arc::new(AtomicUsize::new(chunks_of(&store, &name)));
        Ok(Writer {
            policy: LivePolicy::new(&dir, &name),
            store,
            name,
            notices: Vec::new(),
            indexed,
            indexing: Arc::default(),
            _file_lock: file_lock,
            _dir_lock: dir_lock,
        })
    }

    /// The backing directory.
    pub fn dir(&self) -> &Path {
        &self.store.dir
    }

    /// The store's name within that directory.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// One whole entry, ending in a newline. `timestamp_ms` feeds the
    /// chunk's time window.
    pub fn append(&mut self, timestamp_ms: u64, entry: &[u8]) -> io::Result<()> {
        if entry.last() != Some(&b'\n') {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "an entry ends in a newline",
            ));
        }
        self.append_bytes(timestamp_ms, entry)
    }

    /// A piece of a byte stream, which may end anywhere in a line.
    pub fn append_bytes(&mut self, timestamp_ms: u64, data: &[u8]) -> io::Result<()> {
        let cfg = self.store.cfg;
        let (result, said) = capture(|| self.file()?.append_stamped(data, timestamp_ms, &cfg));
        self.notices.extend(said);
        result
    }

    /// One entry with the write window it was given upstream, which it
    /// keeps.
    pub fn append_windowed(&mut self, first_ms: u64, last_ms: u64, entry: &[u8]) -> io::Result<()> {
        let cfg = self.store.cfg;
        let (result, said) =
            capture(|| self.file()?.append_windowed(entry, first_ms, last_ms, &cfg));
        self.notices.extend(said);
        result
    }

    /// Make what has been appended visible to a live reader. Once per
    /// batch.
    pub fn publish(&mut self) -> io::Result<()> {
        self.file()?.sap_flush()
    }

    /// What has been said since the last time it was collected, here or in
    /// a [`Tick`].
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.notices)
    }

    /// The housekeeping due about once a second: age flush, wal sync,
    /// manifest re-read and retention.
    pub fn tick(&mut self) -> Tick {
        let mut tick = Tick::default();
        let ((), said) = capture(|| {
            tick.errors.extend(self.store.flush_aged());
            tick.errors.extend(self.store.sap_sync_all());
            let policy = self.policy.refresh();
            if self.policy.reparsed {
                tick.errors.extend(self.store.sync_wal_declarations());
            }
            // A head cut renumbers what an index job is reading, so it
            // waits for a later tick.
            let indexing = Arc::clone(&self.indexing);
            let idle = indexing.try_lock();
            if !matches!(idle, Err(TryLockError::WouldBlock)) {
                self.retain(policy, &mut tick);
            }
        });
        self.notices.extend(said);
        tick.notices = self.take_notices();
        if chunks_of(&self.store, &self.name) != self.indexed.load(Ordering::Relaxed) {
            tick.index = self.index_job();
        }
        tick
    }

    /// Flush and sync everything, without retention.
    pub fn flush(&mut self) -> Tick {
        let (errors, said) = capture(|| self.store.flush_all());
        self.notices.extend(said);
        Tick {
            errors,
            notices: self.take_notices(),
            ..Tick::default()
        }
    }

    /// The job that indexes everything flushed so far, if the store
    /// declares an index.
    pub fn index_job(&self) -> Option<IndexJob> {
        crate::bark::index_declared(&self.store.dir, &self.name).then(|| IndexJob {
            dir: self.store.dir.clone(),
            name: self.name.clone(),
            chunks: chunks_of(&self.store, &self.name),
            indexed: Arc::clone(&self.indexed),
            busy: Arc::clone(&self.indexing),
        })
    }

    /// Flush, sync, apply retention and index, then release the store.
    pub fn close(mut self) -> Tick {
        let mut tick = self.flush();
        let indexing = Arc::clone(&self.indexing);
        {
            let _idle = indexing.lock().unwrap_or_else(|e| e.into_inner());
            let ((), said) = capture(|| {
                let policy = self.policy.refresh();
                self.retain(policy, &mut tick);
            });
            tick.notices.extend(said);
        }
        // After retention, so a short-lived writer leaves a complete index.
        if let Some(job) = self.index_job() {
            let (result, said) = job.run();
            tick.notices.extend(said);
            if let Err(e) = result {
                tick.errors.push(FileError::new(
                    &self.name,
                    "grain extend failed",
                    io::Error::other(e),
                ));
            }
        }
        tick
    }

    fn retain(&mut self, policy: crate::bark::Retention, tick: &mut Tick) {
        if !policy.is_some() {
            return;
        }
        let next_seq = self.store.next_seq(&self.name).unwrap_or(0);
        let held =
            crate::registry::TickInterest::default().floor(&policy, &self.policy.fields, next_seq);
        match self.store.enforce_retention(
            &self.name,
            policy.max_age_ms,
            policy.max_comp_bytes,
            held.floor,
        ) {
            Ok(Some(stats)) => {
                tick.retention = Some(Retained {
                    override_record: crate::registry::override_record(
                        &self.name, &policy, &stats, &held,
                    ),
                    stats,
                })
            }
            Ok(None) => {}
            Err(e) => tick
                .errors
                .push(FileError::new(&self.name, "retention failed", e)),
        }
    }

    fn file(&mut self) -> io::Result<&mut store::FileStore> {
        self.store
            .files
            .get_mut(&self.name)
            .ok_or_else(|| io::Error::from_raw_os_error(libc::ENOENT))
    }
}

fn chunks_of(store: &Store, name: &str) -> usize {
    store.files.get(name).map(|f| f.chunks.len()).unwrap_or(0)
}
