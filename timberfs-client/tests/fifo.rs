use std::ffi::CString;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::thread;
use std::time::Duration;

use timberfs_client::{Client, Fallback, Level, Options};

#[test]
fn a_fifo_target_waits_for_its_reader_and_then_writes() {
    let dir = std::env::temp_dir().join(format!("tfs-client-fifo-{}", std::process::id()));
    std::fs::remove_dir_all(&dir).ok();
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("pipe");
    let c = CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);

    let client = Client::new(Options::new().fifo(&path).fallback(Fallback::Hold));
    client.log(
        Level::Info,
        b"2026-12-11T10:11:12.123Z through a pipe\n".to_vec(),
    );
    thread::sleep(Duration::from_millis(300));

    let reader = {
        let path = path.clone();
        thread::spawn(move || {
            let mut got = Vec::new();
            std::fs::File::open(path)
                .unwrap()
                .read_to_end(&mut got)
                .unwrap();
            got
        })
    };
    client.close();
    let got = reader.join().unwrap();
    assert_eq!(
        got,
        b"\x1estream-start\x1fv=1\0\x1eentry\x1flen=40\x002026-12-11T10:11:12.123Z through a pipe\n\0\x1estream-end\0"
    );
    std::fs::remove_dir_all(&dir).ok();
}
