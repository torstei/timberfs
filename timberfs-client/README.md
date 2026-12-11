# timberfs-client

Write log entries to [timberfs](https://github.com/torstei/timberfs) from a
Rust program, through the socket intake or a pipe. The program needs no
store path, no privileges and no configuration of its own: the socket intake
identifies who connected and writes the store that peer's grant names. A
grant is a file in `/etc/timberfs/socket.d/`, in the directory for the kind
of peer. There are two kinds today, and more may follow:

- a systemd unit: `unit/<unit>.conf`, as `unit/checkout.service.conf`
- an LXC container (Incus, LXD, liblxc): `lxc/<name>.conf`, one grant for
  everything running inside it

No file, no access. The keys are in the
[deployment guide](https://github.com/torstei/timberfs/blob/main/docs/deployment.md#every-producer-on-one-socket--timberfs-socketsocket--timberfs-socketservice).

With the `tracing` feature:

```rust,ignore
use timberfs_client::{Options, TimberfsLayer};
use tracing_subscriber::layer::SubscriberExt;

fn main() {
    // Keep the guard to the end of main: dropping it writes what is queued.
    let (layer, _flush) = TimberfsLayer::new(Options::new());
    tracing::subscriber::set_global_default(tracing_subscriber::registry().with(layer)).unwrap();

    tracing::info!(order = 42, "checkout started");
}
```

Each event is one line, `2026-12-11T10:11:12.123Z  INFO checkout: checkout
started order=42`, with the enclosing spans before the target.

## Where lines go

- `Options::new()` is `/run/timberfs/intake.sock`. `.channel("reject")` picks
  one of the peer's stores, a section of its grant.
- `.fifo(path)` writes to a FIFO read by `timberfs append --records` or a
  `timberfs-log@` unit. The FIFO is opened without waiting for a reader and
  retried until there is one.
- Where there is no timberfs at all (a laptop, `cargo run`) the socket does
  not exist, and lines go to stderr. `.fallback(Fallback::Hold)` queues them
  instead.

Logging never blocks and never fails the program. Lines are queued (8192 by
default) and written by a background thread, which reconnects with a growing
delay. A full queue drops the newest line, counted in `Client::stats()`.

## Without tracing

`Writer` speaks the `timberfs-records(5)` stream over any `std::io::Write`,
and `Client` is the threaded connection under the layer. Neither needs the
`tracing` feature.

## What to know

- The intake reads the peer's cgroup when it accepts. A process that
  connects, writes and exits before that can be refused and lose what it
  wrote, so a program that lives only moments can lose its lines.
- A peer with no grant, or outside any unit or container, is refused: the
  intake closes the connection, and the client retries with backoff up to
  30 seconds. Nothing is reported.
- The intake does not acknowledge. A line the kernel took just before a
  connection broke is lost with it.

The version is that of the `timberfs` release it was published with.
