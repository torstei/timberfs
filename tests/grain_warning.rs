//! The "no .grain index" warning means --has could have skipped chunks
//! and cannot. An indexed store has no grain until its first chunk seals,
//! so with nothing in the window the warning would only mislead.

use std::path::PathBuf;
use std::process::{Command, Output};

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("timberfs-grainwarn-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn run(args: &[&str]) -> Output {
    let out = Command::new(env!("CARGO_BIN_EXE_timberfs"))
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
    out
}

fn warns(out: &Output) -> bool {
    String::from_utf8_lossy(&out.stderr).contains("no .grain index")
}

#[test]
fn an_empty_indexed_store_does_not_ask_for_a_reindex() {
    let dir = scratch("empty");
    let log = dir.join("app.log");
    let log = log.to_str().unwrap();
    run(&["create", "--quiet", "--index", log]);
    let out = run(&["query", log, "--has", "error"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!warns(&out), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn an_unindexed_store_with_chunks_still_warns() {
    let dir = scratch("data");
    let src = dir.join("src.log");
    std::fs::write(&src, "2026-10-03T10:00:00Z hello error\n").unwrap();
    let log = dir.join("s.log");
    let log = log.to_str().unwrap();
    run(&["import", "--quiet", src.to_str().unwrap(), "--into", log]);
    let out = run(&["query", log, "--has", "error", "--from", "2020-01-01"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(warns(&out), "{}", String::from_utf8_lossy(&out.stderr));
}
