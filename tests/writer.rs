//! The library writer, used as a program of its own would use it, and read
//! back with the CLI.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use timberfs::writer::{Declarations, Existing, Options, Reason, TimestampRule, Writer};

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Scratch {
        let dir = std::env::temp_dir().join(format!("tfs-writer-{tag}-{}", std::process::id()));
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

fn timberfs(args: &[&str], store: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_timberfs"))
        .args(args)
        .arg(store)
        .env("TIMBERFS_FOLLOWERS", store.with_extension("no-followers"))
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn manifest(store: &Path) -> serde_json::Value {
    let path = format!("{}.bark", store.display());
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn several_stores_in_one_process_read_back_like_any_other() {
    let dir = Scratch::new("several");
    let paths: Vec<PathBuf> = (0..3).map(|i| dir.0.join(format!("s{i}.log"))).collect();
    let declare = Declarations {
        wal: true,
        index: true,
        timestamp: Some(TimestampRule {
            regex: r#""ts":"([^"]+)""#.into(),
            format: "%Y-%m-%dT%H:%M:%SZ".into(),
            utc: true,
        }),
        ..Declarations::default()
    };
    let mut writers: Vec<Writer> = paths
        .iter()
        .map(|p| Writer::open(p, &Options::default(), &declare).unwrap())
        .collect();
    for (i, w) in writers.iter_mut().enumerate() {
        let line = format!("{{\"ts\":\"2026-01-02T03:04:05Z\",\"n\":{i}}}\n");
        w.append(1_767_323_045_000, line.as_bytes()).unwrap();
        w.publish().unwrap();
        let tick = w.tick();
        assert!(tick.errors.is_empty(), "{:?}", tick.errors);
    }
    for w in writers {
        let tick = w.close();
        assert!(tick.errors.is_empty(), "{:?}", tick.errors);
    }

    for (i, p) in paths.iter().enumerate() {
        assert!(timberfs(&["query"], p).contains(&format!("\"n\":{i}")));
        timberfs(&["info"], p);
        assert_eq!(manifest(p)["timestamp_utc"], true);
    }
}

#[test]
fn an_entry_is_whole_and_a_byte_stream_need_not_be() {
    let dir = Scratch::new("entry");
    let path = dir.0.join("a.log");
    let mut w = Writer::open(&path, &Options::default(), &Declarations::default()).unwrap();
    let err = w.append(1, b"half").unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidInput);
    w.append_bytes(1, b"ha").unwrap();
    w.append_bytes(1, b"lf\n").unwrap();
    let _ = w.close();
    assert_eq!(timberfs(&["query"], &path), "half\n");
}

#[test]
fn a_held_store_is_busy_and_names_its_holder() {
    let dir = Scratch::new("busy");
    let path = dir.0.join("a.log");
    let options = Options {
        holder: "tester".into(),
        ..Options::default()
    };
    let _held = Writer::open(&path, &options, &Declarations::default()).unwrap();
    let Err(e) = Writer::open(&path, &options, &Declarations::default()) else {
        panic!("two writers for one store");
    };
    assert!(
        matches!(&e.reason, Reason::Busy { holder: Some(h), .. } if h.contains("tester")),
        "{e}"
    );
}

#[test]
fn an_existing_store_keeps_its_declarations_unless_told_otherwise() {
    let dir = Scratch::new("existing");
    let path = dir.0.join("a.log");
    let retain = |age: &str| Declarations {
        retain: Some(age.into()),
        ..Declarations::default()
    };
    let open = |existing, declare: &Declarations| {
        let options = Options {
            existing,
            // Another test spawning a process holds a copy of every lock
            // between its fork and exec.
            wait_for_writer: Duration::from_secs(5),
            ..Options::default()
        };
        let _ = Writer::open(&path, &options, declare).unwrap().close();
        manifest(&path)["retain"].clone()
    };
    assert_eq!(open(Existing::Keep, &retain("30d")), "30d");
    assert_eq!(open(Existing::Keep, &retain("1d")), "30d");
    assert_eq!(open(Existing::Overwrite, &retain("1d")), "1d");
    assert_eq!(open(Existing::Overwrite, &Declarations::default()), "1d");
}

#[test]
fn declarations_that_cannot_be_used_create_nothing() {
    let dir = Scratch::new("invalid");
    let path = dir.0.join("a.log");
    let declare = Declarations {
        retain: Some("soon".into()),
        ..Declarations::default()
    };
    let Err(e) = Writer::open(&path, &Options::default(), &declare) else {
        panic!("accepted a retention that does not parse");
    };
    assert!(matches!(e.reason, Reason::Invalid(_)), "{e}");
    assert_eq!(std::fs::read_dir(&dir.0).unwrap().count(), 0);
}
