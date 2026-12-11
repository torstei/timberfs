#![cfg(feature = "tracing")]

use std::io::Read;
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::thread;

use timberfs_client::{Fallback, Level, Options, TimberfsLayer};
use tracing_subscriber::layer::SubscriberExt;

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tfs-client-{tag}-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn events_arrive_as_stamped_lines_on_the_channel() {
    let dir = scratch("layer");
    let path = dir.join("intake.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        got
    });

    let options = Options::new()
        .socket(&path)
        .channel("audit")
        .unwrap()
        .fallback(Fallback::Hold);
    let (layer, guard) = TimberfsLayer::new(options);
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::with_default(subscriber, || {
        let span = tracing::info_span!("request", id = 7, late = tracing::field::Empty);
        span.record("late", "x");
        let _in = span.enter();
        tracing::info!(item = 42, who = "ann", "item added");
        tracing::warn!("low stock");
    });
    drop(guard);

    let got = String::from_utf8(server.join().unwrap()).unwrap();
    let got = got
        .strip_suffix("\x1estream-end\0")
        .expect("a finished stream");
    let mut records = got.split('\0');
    assert_eq!(
        records.next(),
        Some("\x1estream-start\x1fv=1\x1fchannel=audit")
    );
    let mut lines = Vec::new();
    while let (Some(header), Some(payload)) = (records.next(), records.next()) {
        assert_eq!(header, format!("\x1eentry\x1flen={}", payload.len()));
        lines.push(payload);
    }
    assert_eq!(lines.len(), 2, "{got:?}");
    let first = lines[0];
    // 2026-12-11T10:11:12.123Z  INFO request{id=7 late="x"}:<target>: item added item=42 who="ann"
    assert_eq!(first.as_bytes()[4], b'-');
    assert_eq!(first.as_bytes()[23], b'Z');
    assert!(
        first[24..]
            .starts_with("  INFO request{id=7 late=\"x\"}:layer: item added item=42 who=\"ann\"\n"),
        "{first:?}"
    );
    assert!(
        lines[1][24..].starts_with("  WARN request{id=7 late=\"x\"}:layer: low stock\n"),
        "{:?}",
        lines[1]
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn lines_wait_for_an_intake_that_is_not_listening_yet() {
    let dir = scratch("late");
    let path = dir.join("intake.sock");
    let client =
        timberfs_client::Client::new(Options::new().socket(&path).fallback(Fallback::Hold));
    client.log(Level::Info, b"2026-12-11T10:11:12.123Z early\n".to_vec());
    thread::sleep(std::time::Duration::from_millis(100));
    let listener = UnixListener::bind(&path).unwrap();
    let server = thread::spawn(move || {
        let (mut conn, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        conn.read_to_end(&mut got).unwrap();
        got
    });
    client.close();
    let got = String::from_utf8(server.join().unwrap()).unwrap();
    assert!(got.ends_with("early\n\0\x1estream-end\0"), "{got:?}");
    assert_eq!(client.stats().sent, 1);
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn with_no_timberfs_on_the_machine_lines_go_to_stderr() {
    let dir = scratch("absent");
    let client = timberfs_client::Client::new(Options::new().socket(dir.join("none.sock")));
    client.log_line(Level::Info, "dev run");
    client.close();
    assert_eq!(client.stats().stderr, 1);
    assert_eq!(client.stats().sent, 0);
    std::fs::remove_dir_all(&dir).ok();
}
