use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use timberfs_client::{Client, Fallback, Level, Options};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tfs-client-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn an_entry_over_the_limit_is_dropped_and_the_connection_goes_on() {
    let dir = scratch("oversize");
    let path = dir.join("intake.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        got
    });

    let client = Client::new(Options::new().socket(&path).fallback(Fallback::Hold));
    client.log(Level::Info, vec![b'x'; 64 << 20]);
    client.log_line(Level::Info, "after");
    client.close();

    let got = String::from_utf8(server.join().unwrap()).unwrap();
    assert_eq!(got.matches("stream-start").count(), 1, "one connection");
    assert!(got.contains("  INFO after\n\0"), "{got:?}");
    let note = got
        .find("  WARN timberfs-client: 1 line dropped\n")
        .expect("a note of the drop");
    assert!(note < got.find("  INFO after").unwrap());
    let stats = client.stats();
    assert_eq!((stats.sent, stats.dropped), (1, 1));
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn closing_is_bounded_when_the_intake_stops_reading() {
    let dir = scratch("stuck");
    let path = dir.join("intake.sock");
    // Accepts, and never reads: the socket buffer fills and a write waits.
    let listener = UnixListener::bind(&path).unwrap();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let held = thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        released.recv().ok();
        drop(conn);
    });

    let client = Client::new(
        Options::new()
            .socket(&path)
            .fallback(Fallback::Hold)
            .capacity(10)
            .write_timeout(Duration::from_millis(200)),
    );
    let line = "x".repeat(1000);
    for _ in 0..4000 {
        client.log_line(Level::Info, &line);
    }
    // The queue is full and the thread is waiting in a write.
    thread::sleep(Duration::from_millis(300));
    let started = Instant::now();
    client.close();
    assert!(
        started.elapsed() < Duration::from_secs(6),
        "close took {:?}",
        started.elapsed()
    );
    assert!(client.stats().sent < 4000);
    release.send(()).unwrap();
    held.join().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_connection_the_peer_closes_at_once_is_counted_as_refused() {
    let dir = scratch("refused");
    let path = dir.join("intake.sock");
    let listener = UnixListener::bind(&path).unwrap();
    // What an intake does to a peer it has no grant for.
    let server = thread::spawn(move || {
        let (conn, _) = listener.accept().unwrap();
        drop(conn);
    });
    let client = Client::new(Options::new().socket(&path).fallback(Fallback::Hold));
    client.log_line(Level::Info, "nobody will read this");
    let deadline = Instant::now() + Duration::from_secs(5);
    while client.stats().refused == 0 {
        assert!(Instant::now() < deadline, "the refusal was never noticed");
        thread::sleep(Duration::from_millis(20));
    }
    server.join().unwrap();
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lines_dropped_while_the_intake_was_away_are_noted_in_the_stream() {
    let dir = scratch("note");
    let path = dir.join("intake.sock");
    let client = Client::new(
        Options::new()
            .socket(&path)
            .fallback(Fallback::Hold)
            .capacity(2),
    );
    for i in 0..8 {
        client.log_line(Level::Info, &format!("n{i}"));
    }
    let dropped = client.stats().dropped;
    assert!(dropped > 0);
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        got
    });
    thread::sleep(Duration::from_millis(600));
    client.close();
    let got = String::from_utf8(server.join().unwrap()).unwrap();
    let note = got
        .find(&format!(
            "  WARN timberfs-client: {dropped} lines dropped\n"
        ))
        .unwrap_or_else(|| panic!("no note of {dropped} lines in {got:?}"));
    assert!(note < got.find("  INFO n0\n").unwrap(), "{got:?}");
    std::fs::remove_dir_all(&dir).ok();
}
