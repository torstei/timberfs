//! What `timberfs-client` writes, read back by timberfs's own record
//! reader: the one format on both sides, checked where it is defined.

use timberfs::records::{Reader, Rec};
use timberfs_client::Writer;

#[test]
fn what_the_client_writes_the_reader_reads() {
    let mut w = Writer::new(Vec::new(), Some("reject")).unwrap();
    w.entry(b"2026-12-11T10:11:12.123Z  INFO a: one\n").unwrap();
    w.entry(b"2026-12-11T10:11:13.000Z ERROR a: two\n  at x\0y\n")
        .unwrap();
    w.entry(b"2026-12-11T10:11:14.000Z  WARN a: no newline")
        .unwrap();
    let mut stream = w.into_inner();
    stream.extend_from_slice(b"\x1estream-end\0");

    let mut reader = Reader::new(stream.as_slice());
    let Some(Rec::Start(fields)) = reader.next_rec().unwrap() else {
        panic!("no stream-start");
    };
    assert!(fields.contains(&("channel".to_string(), "reject".to_string())));
    let mut payloads = Vec::new();
    while let Some(rec) = reader.next_rec().unwrap() {
        if let Rec::Entry(e) = rec {
            payloads.push(e.payload);
        }
    }
    assert_eq!(
        payloads,
        [
            b"2026-12-11T10:11:12.123Z  INFO a: one\n".to_vec(),
            b"2026-12-11T10:11:13.000Z ERROR a: two\n  at x\0y\n".to_vec(),
            b"2026-12-11T10:11:14.000Z  WARN a: no newline\n".to_vec(),
        ]
    );
}
