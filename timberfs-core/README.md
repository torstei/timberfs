# timberfs-core

The [timberfs](https://github.com/torstei/timberfs) log store format and
writer, without the filesystem, intakes or CLI. Link it to write many stores
from one process. The stores are ordinary timberfs stores, which the
`timberfs` commands query and follow.

```rust,no_run
use std::path::Path;
use timberfs_core::writer::{Declarations, Options, Writer};

fn main() -> std::io::Result<()> {
    let mut writer = Writer::open(
        Path::new("/var/log/myapp/app.log"),
        &Options::default(),
        &Declarations::default(),
    )
    .expect("open the store");

    // One whole entry, ending in a newline, with the time it happened (ms).
    writer.append(1_767_323_045_000, b"2026-01-02T03:04:05Z started\n")?;
    // Once per batch, so a live reader sees it.
    writer.publish()?;
    // About once a second: age flush, wal sync, retention.
    let tick = writer.tick();
    assert!(tick.errors.is_empty());

    let last = writer.close();
    assert!(last.errors.is_empty());
    Ok(())
}
```

The library starts no threads, handles no signals and prints nothing: what
went wrong is returned for the caller to report.

The version is that of the `timberfs` release it was published with.
