//! The socket intake, run as the binary and connected to from this test
//! process, so the peer is identified the real way: by its credentials and
//! its cgroup.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use timberfs::socket_intake::{peer_of_cgroup, Peer};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("tfs-socket-{tag}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        Scratch(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// The unit or LXC container this test runs in, or None where it runs in
/// neither, which skips the test.
fn own_peer() -> Option<Peer> {
    peer_of_cgroup(&std::fs::read_to_string("/proc/self/cgroup").ok()?)
}

fn grant(etc: &Path, peer: &Peer, text: &str) {
    let file = peer.grant_file(etc);
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, text).unwrap();
}

struct Intake {
    child: Child,
    socket: PathBuf,
}

impl Intake {
    fn start(etc: &Path, socket: &Path) -> Intake {
        let child = Command::new(env!("CARGO_BIN_EXE_timberfs"))
            .args(["socket-intake", "--etc"])
            .arg(etc)
            .arg("--listen")
            .arg(socket)
            .env("TIMBERFS_FOLLOWERS", etc.join("no-followers"))
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while UnixStream::connect(socket).is_err() {
            assert!(Instant::now() < deadline, "the intake never listened");
            std::thread::sleep(Duration::from_millis(20));
        }
        Intake {
            child,
            socket: socket.to_path_buf(),
        }
    }

    fn send(&self, bytes: &[u8]) {
        let mut s = UnixStream::connect(&self.socket).unwrap();
        s.write_all(bytes).unwrap();
    }

    /// SIGTERM, which flushes every store, and what it said on the way.
    fn stop(self) -> String {
        // Let the last connection be read before the stop.
        std::thread::sleep(Duration::from_millis(300));
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let out = self.child.wait_with_output().unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    }
}

/// A records stream: stream-start, then an entry per item.
fn records(entries: &[&str]) -> Vec<u8> {
    let mut out = b"\x1estream-start\x1fv=1\0".to_vec();
    for e in entries {
        out.extend(entry(e));
    }
    out
}

fn entry(data: &str) -> Vec<u8> {
    format!("\x1eentry\x1flen={}\0{data}\0", data.len()).into_bytes()
}

fn query(store: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_timberfs"))
        .arg("query")
        .arg(store)
        .env("TIMBERFS_FOLLOWERS", store.with_extension("no-followers"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn a_granted_unit_writes_its_store() {
    let Some(peer) = own_peer() else {
        eprintln!("skipped: this test runs in no systemd unit or LXC container");
        return;
    };
    let dir = Scratch::new("granted");
    let store = dir.0.join("out").join("mine.log");
    grant(&dir.0, &peer, &format!("STORE_PATH={}\n", store.display()));
    let intake = Intake::start(&dir.0, &dir.0.join("intake.sock"));
    intake.send(&records(&["first\n", "second\n"]));
    intake.send(&records(&["third\n"]));
    let said = intake.stop();

    let got = query(&store);
    let mut lines: Vec<&str> = got.lines().collect();
    lines.sort();
    assert_eq!(lines, ["first", "second", "third"], "{said}");
    let bark: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(format!("{}.bark", store.display())).unwrap(),
    )
    .unwrap();
    assert_eq!(bark["timberfs.routed_from"], peer.id());
}

#[test]
fn a_records_stream_lands_entry_by_entry() {
    let Some(peer) = own_peer() else {
        eprintln!("skipped: this test runs in no systemd unit or LXC container");
        return;
    };
    let dir = Scratch::new("records");
    let store = dir.0.join("out").join("rec.log");
    grant(&dir.0, &peer, &format!("STORE_PATH={}\n", store.display()));
    let intake = Intake::start(&dir.0, &dir.0.join("intake.sock"));
    let mut stream = records(&["one\n", "two\n"]);
    stream.extend(b"\x1estream-end\0");
    intake.send(&stream);
    let said = intake.stop();
    assert_eq!(query(&store), "one\ntwo\n", "{said}");
}

#[test]
fn a_unit_without_a_grant_is_refused_once() {
    if own_peer().is_none() {
        eprintln!("skipped: this test runs in no systemd unit or LXC container");
        return;
    }
    let dir = Scratch::new("refused");
    grant(&dir.0, &Peer::parse("someone-else.service").unwrap(), "");
    let intake = Intake::start(&dir.0, &dir.0.join("intake.sock"));
    intake.send(&records(&["not mine\n"]));
    intake.send(&records(&["still not mine\n"]));
    let said = intake.stop();
    assert_eq!(said.matches("refusing").count(), 1, "{said}");
    assert!(said.contains("no grant"), "{said}");
}

/// What systemd does for the fd store, enough for one connection: receive
/// `FDSTORE=1` with its fd, and pass it to the next run.
struct FakeSystemd {
    notify: std::os::unix::net::UnixDatagram,
    notify_path: PathBuf,
}

impl FakeSystemd {
    fn new(dir: &Path) -> FakeSystemd {
        let notify_path = dir.join("notify");
        let notify = std::os::unix::net::UnixDatagram::bind(&notify_path).unwrap();
        notify
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        FakeSystemd {
            notify,
            notify_path,
        }
    }

    /// The next notify message, and the fd it carried.
    fn recv(&self) -> (String, Option<std::os::fd::OwnedFd>) {
        use std::os::fd::{AsRawFd, FromRawFd};
        let mut buf = [0u8; 4096];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        let mut control = [0u8; 64];
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = control.len() as _;
        let n = unsafe { libc::recvmsg(self.notify.as_raw_fd(), &mut msg, 0) };
        assert!(n >= 0, "{}", std::io::Error::last_os_error());
        let mut fd = None;
        unsafe {
            let cmsg = libc::CMSG_FIRSTHDR(&msg);
            if !cmsg.is_null() && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let raw = std::ptr::read_unaligned(libc::CMSG_DATA(cmsg) as *const libc::c_int);
                fd = Some(std::os::fd::OwnedFd::from_raw_fd(raw));
            }
        }
        (String::from_utf8_lossy(&buf[..n as usize]).into_owned(), fd)
    }

    /// Run the intake as systemd would: the listener, then the stored
    /// fds, from fd 3, named in LISTEN_FDNAMES.
    fn start(&self, etc: &Path, state: &Path, fds: &[(&dyn std::os::fd::AsRawFd, &str)]) -> Child {
        use std::os::unix::process::CommandExt;
        let raw: Vec<i32> = fds.iter().map(|(f, _)| f.as_raw_fd()).collect();
        let names: Vec<&str> = fds.iter().map(|(_, n)| *n).collect();
        let mut cmd = Command::new("sh");
        // `exec` keeps the shell's pid, which is what LISTEN_PID must name.
        cmd.arg("-c")
            .arg("LISTEN_PID=$$ exec \"$0\" \"$@\"")
            .arg(env!("CARGO_BIN_EXE_timberfs"))
            .args(["socket-intake", "--etc"])
            .arg(etc)
            .arg("--state")
            .arg(state)
            .env("LISTEN_FDS", raw.len().to_string())
            .env("LISTEN_FDNAMES", names.join(":"))
            .env("NOTIFY_SOCKET", &self.notify_path)
            .env("TIMBERFS_FOLLOWERS", etc.join("no-followers"))
            .stderr(Stdio::piped());
        unsafe {
            cmd.pre_exec(move || {
                let high: Vec<i32> = raw
                    .iter()
                    .map(|&fd| libc::fcntl(fd, libc::F_DUPFD, 100))
                    .collect();
                for (i, fd) in high.into_iter().enumerate() {
                    if fd < 0 || libc::dup2(fd, 3 + i as i32) < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                }
                Ok(())
            });
        }
        cmd.spawn().unwrap()
    }
}

fn stop(child: Child) -> String {
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let out = child.wait_with_output().unwrap();
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(out.status.success(), "{said}");
    said
}

#[test]
fn a_restart_loses_nothing_a_connection_sent() {
    let Some(peer) = own_peer() else {
        eprintln!("skipped: this test runs in no systemd unit or LXC container");
        return;
    };
    let dir = Scratch::new("restart");
    let store = dir.0.join("out").join("kept.log");
    let state = dir.0.join("state");
    grant(&dir.0, &peer, &format!("STORE_PATH={}\n", store.display()));
    let systemd = FakeSystemd::new(&dir.0);
    let listener = std::os::unix::net::UnixListener::bind(dir.0.join("intake.sock")).unwrap();

    let first = systemd.start(&dir.0, &state, &[(&listener, "intake.socket")]);
    let mut producer = UnixStream::connect(dir.0.join("intake.sock")).unwrap();
    // A whole entry, then part of the next.
    let half = entry("half an entry\n");
    let mut opening = records(&["before\n"]);
    opening.extend(&half[..half.len() - 6]);
    producer.write_all(&opening).unwrap();
    let (stored, fd) = systemd.recv();
    assert!(stored.starts_with("FDSTORE=1\nFDNAME="), "{stored}");
    let fdname = stored
        .lines()
        .find_map(|l| l.strip_prefix("FDNAME="))
        .unwrap()
        .to_string();
    let conn = fd.expect("the connection's fd");
    std::thread::sleep(Duration::from_millis(500));
    let said = stop(first);

    // Written while nothing is reading: it waits in the socket.
    producer.write_all(&half[half.len() - 6..]).unwrap();
    producer.write_all(&entry("while down\n")).unwrap();

    let second = systemd.start(&dir.0, &state, &[(&listener, "listen"), (&conn, &fdname)]);
    producer.write_all(&entry("after\n")).unwrap();
    drop(producer);
    let (removed, _) = systemd.recv();
    assert_eq!(removed, format!("FDSTOREREMOVE=1\nFDNAME={fdname}\n"));
    let said2 = stop(second);

    assert_eq!(
        query(&store),
        "before\nhalf an entry\nwhile down\nafter\n",
        "first run:\n{said}\nsecond run:\n{said2}"
    );
}

#[test]
fn a_channel_named_in_stream_start_survives_a_restart() {
    let Some(peer) = own_peer() else {
        eprintln!("skipped: this test runs in no systemd unit or LXC container");
        return;
    };
    let dir = Scratch::new("channels");
    let out = dir.0.join("out");
    let state = dir.0.join("state");
    grant(
        &dir.0,
        &peer,
        &format!(
            "STORE_PATH={0}/main.log\n[audit]\nSTORE_PATH={0}/audit.log\n",
            out.display()
        ),
    );
    let systemd = FakeSystemd::new(&dir.0);
    let listener = std::os::unix::net::UnixListener::bind(dir.0.join("intake.sock")).unwrap();

    let first = systemd.start(&dir.0, &state, &[(&listener, "intake.socket")]);
    let mut producer = UnixStream::connect(dir.0.join("intake.sock")).unwrap();
    // A whole entry, then half of the next.
    producer
        .write_all(b"\x1estream-start\x1fv=1\x1fchannel=audit\0\x1eentry\x1flen=3\0a1\n\0\x1eentry\x1flen=3\0a")
        .unwrap();
    let (stored, fd) = systemd.recv();
    let fdname = stored
        .lines()
        .find_map(|l| l.strip_prefix("FDNAME="))
        .unwrap()
        .to_string();
    assert!(fdname.ends_with("+audit"), "{stored}");
    let conn = fd.expect("the connection's fd");
    std::thread::sleep(Duration::from_millis(500));
    let said = stop(first);

    let second = systemd.start(
        &dir.0,
        &state,
        &[(&listener, "intake.socket"), (&conn, &fdname)],
    );
    producer.write_all(b"2\n\0").unwrap();
    drop(producer);
    let (removed, _) = systemd.recv();
    assert_eq!(removed, format!("FDSTOREREMOVE=1\nFDNAME={fdname}\n"));
    let said2 = stop(second);

    let runs = format!("first run:\n{said}\nsecond run:\n{said2}");
    assert_eq!(query(&out.join("audit.log")), "a1\na2\n", "{runs}");
    let files: Vec<String> = std::fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(!files.iter().any(|f| f.starts_with("main")), "{files:?}");
}

fn create(etc: &Path, peers: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_timberfs"))
        .args(["socket-intake-create", "--etc"])
        .arg(etc)
        .args(peers)
        .env("TIMBERFS_FOLLOWERS", etc.join("no-followers"))
        .output()
        .unwrap()
}

#[test]
fn create_makes_the_declared_stores_and_leaves_existing_ones() {
    let s = Scratch::new("create");
    let etc = s.0.join("etc");
    let logs = s.0.join("logs");
    let unit = |name: &str, text: String| {
        let file = Peer::parse(name).unwrap().grant_file(&etc);
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(file, text).unwrap();
    };
    unit(
        "exim.service",
        format!(
            "STORE_PATH={0}/exim/main.log\nDECLARE=retain=90d app=mail\n\n[reject]\nSTORE_PATH={0}/exim/reject.log\nDECLARE=retain=365d\n",
            logs.display()
        ),
    );
    unit("worker@.service", "STORE=worker-%i\n".to_string());
    std::fs::write(etc.join("socket.conf"), "").unwrap();

    let out = create(&etc, &[]);
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(said.contains("worker@.service: skipped"), "{said}");
    for (dir, name) in [("exim", "main.log"), ("exim", "reject.log")] {
        assert!(
            timberfs::format::rings_path(&logs.join(dir), name).exists(),
            "{name} not created"
        );
    }
    let manifest = timberfs::bark::load(&logs.join("exim"), "reject.log").unwrap();
    assert_eq!(manifest[timberfs::bark::ROUTED_FROM], "exim.service");
    assert!(
        format!("{manifest:?}").contains("365d"),
        "retention declared: {manifest:?}"
    );

    // A second run finds both and leaves them as they are.
    let again = create(&etc, &["exim.service"]);
    let said = String::from_utf8_lossy(&again.stdout);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(said.matches("exists").count(), 2, "{said}");

    // A template named outright is skipped as it is when scanning.
    let tpl = create(&etc, &["worker@.service"]);
    assert!(tpl.status.success(), "{tpl:?}");
    assert!(
        String::from_utf8_lossy(&tpl.stdout).contains("worker@.service: skipped"),
        "{tpl:?}"
    );

    // A store another peer writes is not `exists` for this one: the intake
    // would refuse it, so this does too.
    unit(
        "intruder.service",
        format!("STORE_PATH={}/exim/main.log\n", logs.display()),
    );
    let taken = create(&etc, &["intruder.service"]);
    assert!(!taken.status.success(), "{taken:?}");
    assert!(
        String::from_utf8_lossy(&taken.stderr).contains("one store takes one source"),
        "{taken:?}"
    );

    // A peer with no grant, named outright, is an error.
    let none = create(&etc, &["nobody.service"]);
    assert!(!none.status.success());
}
