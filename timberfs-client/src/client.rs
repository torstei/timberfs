use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::level::{stamp, Level};
use crate::writer::{check_channel, Writer};

/// Where the socket intake listens.
pub const DEFAULT_SOCKET: &str = "/run/timberfs/intake.sock";

const FIRST_RETRY: Duration = Duration::from_millis(200);
const LAST_RETRY: Duration = Duration::from_secs(30);
/// A connection that lasted this long was working, so its end starts the
/// retries over. One that ends sooner is refused or broken and backs off.
const STABLE: Duration = Duration::from_secs(10);
/// How long closing waits for what is queued.
const CLOSE_GRACE: Duration = Duration::from_secs(2);
/// How often an idle thread looks at whether it is closing.
const IDLE: Duration = Duration::from_millis(100);

/// What the stream is written to.
#[derive(Clone, Debug)]
pub enum Target {
    /// A socket intake's unix socket. The intake names the store from the
    /// connecting peer's grant.
    Socket(PathBuf),
    /// A FIFO read by `timberfs append --records` or a `timberfs-log@`
    /// unit.
    Fifo(PathBuf),
}

/// What happens to a line while the target does not exist, as on a
/// machine with no timberfs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fallback {
    /// Lines wait in the queue, and are dropped when it is full.
    Hold,
    /// Lines go to stderr. Under systemd, where stderr is the journal,
    /// each carries a `<N>` priority prefix from its level.
    Stderr,
}

#[derive(Clone, Debug)]
pub struct Options {
    target: Target,
    channel: Option<String>,
    capacity: usize,
    fallback: Fallback,
    write_timeout: Duration,
    journal: bool,
}

impl Options {
    /// The socket intake at [`DEFAULT_SOCKET`], falling back to stderr.
    pub fn new() -> Options {
        Options {
            target: Target::Socket(PathBuf::from(DEFAULT_SOCKET)),
            channel: None,
            capacity: 8192,
            fallback: Fallback::Stderr,
            write_timeout: Duration::from_secs(5),
            journal: std::env::var_os("JOURNAL_STREAM").is_some(),
        }
    }

    pub fn target(mut self, target: Target) -> Options {
        self.target = target;
        self
    }

    pub fn socket(self, path: impl AsRef<Path>) -> Options {
        self.target(Target::Socket(path.as_ref().to_path_buf()))
    }

    pub fn fifo(self, path: impl AsRef<Path>) -> Options {
        self.target(Target::Fifo(path.as_ref().to_path_buf()))
    }

    /// Which of the peer's stores a socket intake writes. A name its grant
    /// does not list is refused there, unless the grant has a `FALLBACK=`.
    pub fn channel(mut self, channel: &str) -> io::Result<Options> {
        check_channel(channel)?;
        self.channel = Some(channel.to_string());
        Ok(self)
    }

    /// Lines held while the target is away or slow. A full queue drops the
    /// newest line, counted in [`Stats::dropped`].
    pub fn capacity(mut self, lines: usize) -> Options {
        self.capacity = lines.max(1);
        self
    }

    pub fn fallback(mut self, fallback: Fallback) -> Options {
        self.fallback = fallback;
        self
    }

    /// How long one write may wait for a target that has stopped reading,
    /// five seconds by default. The connection is then dropped and opened
    /// again, with the line that did not go.
    pub fn write_timeout(mut self, timeout: Duration) -> Options {
        self.write_timeout = timeout;
        self
    }

    /// Whether a line on stderr carries a `<N>` priority prefix for
    /// journald. Default: whether `JOURNAL_STREAM` is set.
    pub fn journal_priorities(mut self, on: bool) -> Options {
        self.journal = on;
        self
    }
}

impl Default for Options {
    fn default() -> Options {
        Options::new()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Lines written to the target.
    pub sent: u64,
    /// Lines written to stderr by [`Fallback::Stderr`].
    pub stderr: u64,
    /// Lines lost: the queue was full, the line was over the intake's
    /// 64 MiB limit, or the target stayed away through [`Client::close`].
    pub dropped: u64,
    /// Connections the peer closed soon after they opened. A socket intake
    /// does that to a peer it has no grant for.
    pub refused: u64,
}

#[derive(Default)]
struct Shared {
    closing: AtomicBool,
    sent: AtomicU64,
    stderr: AtomicU64,
    dropped: AtomicU64,
    refused: AtomicU64,
}

enum Msg {
    Line(Level, Vec<u8>),
    /// Wakes an idle thread to look at `closing`.
    Wake,
}

/// A connection to a target, kept on a background thread. [`Client::log`]
/// never blocks and never fails: the thread connects, reconnects with a
/// growing delay, and writes. The intake does not acknowledge, so a line
/// the kernel took just before a connection broke is lost with it.
pub struct Client {
    tx: SyncSender<Msg>,
    shared: Arc<Shared>,
    done: Mutex<Option<Receiver<()>>>,
}

impl Client {
    pub fn new(options: Options) -> Client {
        let (tx, rx) = sync_channel(options.capacity);
        let (done_tx, done) = sync_channel(1);
        let shared = Arc::new(Shared::default());
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("timberfs-client".into())
            .spawn(move || {
                run(rx, options, &thread_shared);
                done_tx.send(()).ok();
            })
            .expect("spawn the timberfs client thread");
        Client {
            tx,
            shared,
            done: Mutex::new(Some(done)),
        }
    }

    /// Queues one entry that already carries its timestamp, a stamped line
    /// and its continuation lines. `level` is for the stderr fallback; it
    /// is not added to the entry.
    pub fn log(&self, level: Level, entry: Vec<u8>) {
        match self.tx.try_send(Msg::Line(level, entry)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Stamps `message` with the time now and `level`, see [`stamp`], and
    /// queues it.
    pub fn log_line(&self, level: Level, message: &str) {
        self.log(level, stamp(level, message).into_bytes());
    }

    pub fn stats(&self) -> Stats {
        Stats {
            sent: self.shared.sent.load(Ordering::Relaxed),
            stderr: self.shared.stderr.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
            refused: self.shared.refused.load(Ordering::Relaxed),
        }
    }

    /// Writes what is queued and stops the thread. Call it before a
    /// short-lived program exits. Later lines are dropped.
    ///
    /// Bounded at four seconds: a target that is away gets two seconds
    /// before the rest of the queue is dropped, and a thread stuck in a
    /// write is left behind, to end with the program.
    pub fn close(&self) {
        let Some(done) = self.done.lock().unwrap().take() else {
            return;
        };
        self.shared.closing.store(true, Ordering::Release);
        // A full queue means a busy thread, which looks at `closing` as it
        // drains; the wake is only for an idle one.
        self.tx.try_send(Msg::Wake).ok();
        done.recv_timeout(2 * CLOSE_GRACE).ok();
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

type Conn = Writer<Box<dyn Write + Send>>;

/// An open connection.
struct Live {
    conn: Conn,
    /// The socket's descriptor, to ask whether the peer closed it. The
    /// stream inside `conn` owns it.
    fd: Option<RawFd>,
    opened: Instant,
    /// Entries written to it, not counting what the client adds itself.
    written: u64,
}

impl Live {
    /// Whether the peer has closed its end. The intake never writes to a
    /// producer, so a socket with anything to read has reached its end.
    fn peer_closed(&self) -> bool {
        let Some(fd) = self.fd else {
            return false;
        };
        let mut byte = 0u8;
        // SAFETY: a one-byte buffer of ours, and a descriptor `conn` owns.
        let n = unsafe {
            libc::recv(
                fd,
                (&mut byte as *mut u8).cast(),
                1,
                libc::MSG_PEEK | libc::MSG_DONTWAIT,
            )
        };
        n == 0
    }
}

fn open(options: &Options) -> io::Result<Live> {
    let mut fd = None;
    let out: Box<dyn Write + Send> = match &options.target {
        Target::Socket(path) => {
            let stream = UnixStream::connect(path)?;
            stream.set_write_timeout(Some(options.write_timeout))?;
            fd = Some(stream.as_raw_fd());
            Box::new(stream)
        }
        Target::Fifo(path) => Box::new(Fifo {
            file: open_fifo(path)?,
            timeout: options.write_timeout,
        }),
    };
    Ok(Live {
        conn: Writer::new(out, options.channel.as_deref())?,
        fd,
        opened: Instant::now(),
        written: 0,
    })
}

/// Opens a FIFO for writing without waiting for a reader: with none, the
/// open fails (ENXIO) and is retried, rather than parking the thread where
/// `close` cannot reach it.
fn open_fifo(path: &Path) -> io::Result<std::fs::File> {
    OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)
}

/// A non-blocking FIFO that waits for room, for a bounded time.
struct Fifo {
    file: std::fs::File,
    timeout: Duration,
}

impl Write for Fifo {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let deadline = Instant::now() + self.timeout;
        loop {
            match self.file.write(buf) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                    let mut fd = libc::pollfd {
                        fd: self.file.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let ms = left.as_millis().min(i32::MAX as u128) as i32;
                    // SAFETY: one initialised pollfd, and a count of one.
                    unsafe { libc::poll(&mut fd, 1, ms) };
                }
                other => return other,
            }
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// What goes to stderr for a line: itself, with journald's priority prefix
/// when asked, and a final newline.
fn stderr_line(level: Level, line: &[u8], journal: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len() + 4);
    if journal {
        out.extend_from_slice(format!("<{}>", level.syslog()).as_bytes());
    }
    out.extend_from_slice(line);
    if !line.ends_with(b"\n") {
        out.push(b'\n');
    }
    out
}

/// A write that failed because the other end is gone.
fn is_hangup(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::BrokenPipe
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::NotConnected
    )
}

/// What came of writing one line to the connection.
enum Outcome {
    Sent,
    /// Refused as it is, so the connection is fine.
    Refused,
    /// The connection is lost; `hangup` when the other end closed it.
    Lost {
        hangup: bool,
    },
}

struct Thread<'a> {
    options: Options,
    shared: &'a Shared,
    live: Option<Live>,
    backoff: Duration,
    retry_at: Instant,
    /// The target does not exist, as on a machine with no timberfs.
    absent: bool,
    /// A refusal has been reported since the last connection that lasted.
    warned: bool,
    /// How many of the dropped lines the stream has been told about.
    told: u64,
}

impl Thread<'_> {
    /// The connection is gone. When the peer closed it soon after it opened,
    /// say so once on stderr: the intake does this to a peer it has no
    /// grant for, and the lines written meanwhile went nowhere.
    fn lose(&mut self, hangup: bool) {
        let Some(live) = self.live.take() else {
            return;
        };
        let age = live.opened.elapsed();
        if age > STABLE {
            self.backoff = FIRST_RETRY;
            self.warned = false;
        } else if hangup {
            self.shared.refused.fetch_add(1, Ordering::Relaxed);
            if !self.warned {
                self.warned = true;
                self.report(age, live.written);
            }
        }
        self.retry_at = Instant::now() + self.backoff;
        self.backoff = (self.backoff * 2).min(LAST_RETRY);
    }

    fn report(&self, age: Duration, written: u64) {
        let (Target::Socket(path) | Target::Fifo(path)) = &self.options.target;
        let mut text = format!(
            "timberfs-client: {} closed the connection {} ms after it opened; \
             the {written} line(s) written to it may be lost.",
            path.display(),
            age.as_millis()
        );
        if matches!(self.options.target, Target::Socket(_)) {
            text.push_str(
                " A socket intake does this to a peer it has no grant for: \
                 see /etc/timberfs/socket.d/ and the journal of timberfs-socket.service.",
            );
        }
        io::stderr()
            .lock()
            .write_all(&stderr_line(
                Level::Warn,
                text.as_bytes(),
                self.options.journal,
            ))
            .ok();
    }

    /// Writes `line`, after a note of the lines dropped since the last one.
    fn write(&mut self, line: &[u8]) -> Outcome {
        let Some(live) = self.live.as_mut() else {
            return Outcome::Lost { hangup: false };
        };
        if live.peer_closed() {
            return Outcome::Lost { hangup: true };
        }
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        if dropped > self.told {
            let n = dropped - self.told;
            let note = stamp(
                Level::Warn,
                &format!(
                    "timberfs-client: {n} line{} dropped",
                    if n == 1 { "" } else { "s" }
                ),
            );
            match live.conn.entry(note.as_bytes()) {
                Ok(()) => self.told = dropped,
                Err(e) => {
                    return Outcome::Lost {
                        hangup: is_hangup(&e),
                    }
                }
            }
        }
        match live.conn.entry(line) {
            Ok(()) => {
                live.written += 1;
                Outcome::Sent
            }
            Err(e) if e.kind() == io::ErrorKind::InvalidInput => Outcome::Refused,
            Err(e) => Outcome::Lost {
                hangup: is_hangup(&e),
            },
        }
    }
}

fn run(rx: Receiver<Msg>, options: Options, shared: &Shared) {
    let mut t = Thread {
        options,
        shared,
        live: None,
        backoff: FIRST_RETRY,
        retry_at: Instant::now(),
        absent: false,
        warned: false,
        told: 0,
    };
    let mut closing_since: Option<Instant> = None;

    'lines: loop {
        let (level, line) = match rx.recv_timeout(IDLE) {
            Ok(Msg::Line(level, line)) => (level, line),
            Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {
                if shared.closing.load(Ordering::Acquire) {
                    break;
                }
                if t.live.as_ref().is_some_and(Live::peer_closed) {
                    t.lose(true);
                }
                continue;
            }
            Err(RecvTimeoutError::Disconnected) => break,
        };
        loop {
            let now = Instant::now();
            if t.live.is_none() && now >= t.retry_at {
                match open(&t.options) {
                    Ok(live) => {
                        t.live = Some(live);
                        t.absent = false;
                    }
                    Err(e) => {
                        t.absent = e.kind() == io::ErrorKind::NotFound;
                        t.retry_at = now + t.backoff;
                        t.backoff = (t.backoff * 2).min(LAST_RETRY);
                    }
                }
            }
            if t.live.is_some() {
                match t.write(&line) {
                    Outcome::Sent => {
                        shared.sent.fetch_add(1, Ordering::Relaxed);
                        continue 'lines;
                    }
                    Outcome::Refused => {
                        shared.dropped.fetch_add(1, Ordering::Relaxed);
                        continue 'lines;
                    }
                    Outcome::Lost { hangup } => {
                        t.lose(hangup);
                        continue;
                    }
                }
            }
            if t.absent && t.options.fallback == Fallback::Stderr {
                io::stderr()
                    .lock()
                    .write_all(&stderr_line(level, &line, t.options.journal))
                    .ok();
                shared.stderr.fetch_add(1, Ordering::Relaxed);
                continue 'lines;
            }
            if shared.closing.load(Ordering::Acquire) {
                let since = *closing_since.get_or_insert(now);
                if since.elapsed() > CLOSE_GRACE {
                    shared.dropped.fetch_add(1, Ordering::Relaxed);
                    continue 'lines;
                }
            }
            std::thread::sleep(
                t.retry_at
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(50)),
            );
        }
    }
    if let Some(live) = t.live.take() {
        live.conn.finish().ok();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stderr_line_carries_its_priority_only_for_the_journal() {
        let line = b"2026-12-11T10:11:12.123Z ERROR boom";
        assert_eq!(
            stderr_line(Level::Error, line, true),
            b"<3>2026-12-11T10:11:12.123Z ERROR boom\n"
        );
        assert_eq!(stderr_line(Level::Info, b"x\n", true), b"<6>x\n".to_vec());
        assert_eq!(stderr_line(Level::Warn, b"x\n", false), b"x\n".to_vec());
    }
}
