use std::fs::OpenOptions;
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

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

/// What the stream is written to.
#[derive(Clone, Debug)]
pub enum Target {
    /// A socket intake's unix socket. The intake names the store from the
    /// connecting unit's grant.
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
    /// Lines go to stderr.
    Stderr,
}

#[derive(Clone, Debug)]
pub struct Options {
    target: Target,
    channel: Option<String>,
    capacity: usize,
    fallback: Fallback,
}

impl Options {
    /// The socket intake at [`DEFAULT_SOCKET`], falling back to stderr.
    pub fn new() -> Options {
        Options {
            target: Target::Socket(PathBuf::from(DEFAULT_SOCKET)),
            channel: None,
            capacity: 8192,
            fallback: Fallback::Stderr,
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

    /// Which of the unit's stores a socket intake writes. A name its grant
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
    /// Lines lost: the queue was full, or the target stayed away through
    /// [`Client::close`].
    pub dropped: u64,
}

#[derive(Default)]
struct Shared {
    closing: AtomicBool,
    sent: AtomicU64,
    stderr: AtomicU64,
    dropped: AtomicU64,
}

enum Msg {
    Line(Vec<u8>),
    Close,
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

    /// Queues one entry: a stamped line and its continuation lines.
    pub fn log(&self, entry: Vec<u8>) {
        match self.tx.try_send(Msg::Line(entry)) {
            Ok(()) => {}
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn stats(&self) -> Stats {
        Stats {
            sent: self.shared.sent.load(Ordering::Relaxed),
            stderr: self.shared.stderr.load(Ordering::Relaxed),
            dropped: self.shared.dropped.load(Ordering::Relaxed),
        }
    }

    /// Writes what is queued, waiting up to two seconds for a target that
    /// is away or stuck, and stops the thread. Call it before a short-lived
    /// program exits. Later lines are dropped.
    pub fn close(&self) {
        let Some(done) = self.done.lock().unwrap().take() else {
            return;
        };
        self.shared.closing.store(true, Ordering::Release);
        // A blocking send: the thread drains the queue, or gives up on it
        // within the grace.
        if self.tx.send(Msg::Close).is_ok() {
            // A thread stuck in a write is left behind after the grace.
            done.recv_timeout(2 * CLOSE_GRACE).ok();
        }
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        self.close();
    }
}

type Conn = Writer<Box<dyn Write + Send>>;

fn open(options: &Options) -> io::Result<Conn> {
    let out: Box<dyn Write + Send> = match &options.target {
        Target::Socket(path) => Box::new(UnixStream::connect(path)?),
        Target::Fifo(path) => Box::new(open_fifo(path)?),
    };
    Writer::new(out, options.channel.as_deref())
}

/// Opens a FIFO for writing without waiting for a reader: with none, the
/// open fails (ENXIO) and is retried, rather than parking the thread where
/// `close` cannot reach it.
fn open_fifo(path: &Path) -> io::Result<std::fs::File> {
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let fd = file.as_raw_fd();
    // SAFETY: fcntl on a descriptor `file` owns.
    let blocking = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) >= 0
    };
    if blocking {
        Ok(file)
    } else {
        Err(io::Error::last_os_error())
    }
}

fn run(rx: Receiver<Msg>, options: Options, shared: &Shared) {
    let mut conn: Option<Conn> = None;
    let mut opened = Instant::now();
    let mut backoff = FIRST_RETRY;
    let mut retry_at = Instant::now();
    let mut absent = false;
    let mut closing_since: Option<Instant> = None;

    'lines: while let Ok(Msg::Line(line)) = rx.recv() {
        loop {
            let now = Instant::now();
            if conn.is_none() && now >= retry_at {
                match open(&options) {
                    Ok(c) => {
                        conn = Some(c);
                        opened = now;
                        absent = false;
                    }
                    Err(e) => {
                        absent = e.kind() == io::ErrorKind::NotFound;
                        retry_at = now + backoff;
                        backoff = (backoff * 2).min(LAST_RETRY);
                    }
                }
            }
            if let Some(c) = conn.as_mut() {
                if c.entry(&line).is_ok() {
                    shared.sent.fetch_add(1, Ordering::Relaxed);
                    continue 'lines;
                }
                conn = None;
                if opened.elapsed() > STABLE {
                    backoff = FIRST_RETRY;
                }
                retry_at = Instant::now() + backoff;
                backoff = (backoff * 2).min(LAST_RETRY);
                continue;
            }
            if absent && options.fallback == Fallback::Stderr {
                let mut err = io::stderr().lock();
                err.write_all(&line).ok();
                if !line.ends_with(b"\n") {
                    err.write_all(b"\n").ok();
                }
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
                retry_at
                    .saturating_duration_since(now)
                    .min(Duration::from_millis(50)),
            );
        }
    }
    if let Some(conn) = conn {
        conn.finish().ok();
    }
}
