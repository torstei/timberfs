use std::io::{self, Write};

/// The longest an entry the intake takes can be.
pub const MAX_ENTRY: usize = 64 << 20;

/// A channel name is 1 to 64 letters, digits, `-` and `_`.
pub fn check_channel(name: &str) -> io::Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("channel {name:?}: 1 to 64 letters, digits, '-' and '_'"),
        ))
    }
}

/// A `timberfs-records(5)` stream written to `W`.
///
/// Each entry goes out in one `write_all`, so a stream shared with another
/// writer through a pipe is not interleaved inside a record while the
/// entry is within `PIPE_BUF`.
pub struct Writer<W: Write> {
    out: W,
    buf: Vec<u8>,
}

impl<W: Write> Writer<W> {
    /// Opens the stream by writing its `stream-start`. `channel` selects
    /// one of the unit's stores at a socket intake and is left out of the
    /// stream when `None`.
    pub fn new(mut out: W, channel: Option<&str>) -> io::Result<Writer<W>> {
        let mut start = b"\x1estream-start\x1fv=1".to_vec();
        if let Some(channel) = channel {
            check_channel(channel)?;
            start.extend_from_slice(b"\x1fchannel=");
            start.extend_from_slice(channel.as_bytes());
        }
        start.push(0);
        out.write_all(&start)?;
        Ok(Writer {
            out,
            buf: Vec::new(),
        })
    }

    /// One entry: a stamped line and its continuation lines. A missing
    /// final newline is added.
    pub fn entry(&mut self, payload: &[u8]) -> io::Result<()> {
        let newline = !payload.ends_with(b"\n");
        let len = payload.len() + usize::from(newline);
        if len > MAX_ENTRY {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("an entry of {len} bytes is over the {MAX_ENTRY}-byte limit"),
            ));
        }
        self.buf.clear();
        self.buf.extend_from_slice(b"\x1eentry\x1flen=");
        self.buf.extend_from_slice(len.to_string().as_bytes());
        self.buf.push(0);
        self.buf.extend_from_slice(payload);
        if newline {
            self.buf.push(b'\n');
        }
        self.buf.push(0);
        self.out.write_all(&self.buf)
    }

    /// Ends the stream. One that stops without it reads as truncated to
    /// `timberfs append --records`, which commits what it has and reports
    /// the producer died; the socket intake ignores it.
    pub fn finish(mut self) -> io::Result<W> {
        self.out.write_all(b"\x1estream-end\0")?;
        self.out.flush()?;
        Ok(self.out)
    }

    pub fn flush(&mut self) -> io::Result<()> {
        self.out.flush()
    }

    pub fn into_inner(self) -> W {
        self.out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_stream_opens_with_its_version_and_channel() {
        let w = Writer::new(Vec::new(), Some("reject")).unwrap();
        assert_eq!(
            w.into_inner(),
            b"\x1estream-start\x1fv=1\x1fchannel=reject\0"
        );
        let w = Writer::new(Vec::new(), None).unwrap();
        assert_eq!(w.into_inner(), b"\x1estream-start\x1fv=1\0");
    }

    #[test]
    fn a_bad_channel_is_refused_before_anything_is_written() {
        for bad in ["", "a b", "a/b", "é", &"x".repeat(65)] {
            assert!(Writer::new(Vec::new(), Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn an_entry_is_framed_by_its_length_and_ends_in_a_newline() {
        let mut w = Writer::new(Vec::new(), None).unwrap();
        w.entry(b"one\n").unwrap();
        w.entry(b"two\0\nthree").unwrap();
        let out = w.into_inner();
        let body = &out[b"\x1estream-start\x1fv=1\0".len()..];
        assert_eq!(
            body,
            b"\x1eentry\x1flen=4\0one\n\0\x1eentry\x1flen=11\0two\0\nthree\n\0".as_slice()
        );
    }

    #[test]
    fn a_finished_stream_ends_with_stream_end() {
        let mut w = Writer::new(Vec::new(), None).unwrap();
        w.entry(b"x\n").unwrap();
        let out = w.finish().unwrap();
        assert!(out.ends_with(b"x\n\0\x1estream-end\0"));
    }

    #[test]
    fn an_entry_over_the_limit_is_refused() {
        let mut w = Writer::new(Vec::new(), None).unwrap();
        assert!(w.entry(&vec![b'x'; MAX_ENTRY]).is_err());
    }
}
