//! The producer the VM suite runs as a systemd unit.
//!
//!   vm_logger socket [CHANNEL]    through the socket intake
//!   vm_logger fifo PATH           through a FIFO read by `timberfs append --records`
//!
//! It stays up a moment after logging, as a service does: the intake reads
//! a peer's cgroup after it accepts, and a process that has already exited
//! is refused.

use std::time::Duration;

use timberfs_client::{Fallback, Options, TimberfsLayer};
use tracing_subscriber::layer::SubscriberExt;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let options = match args.as_slice() {
        [mode, rest @ ..] if mode == "socket" => match rest {
            [channel] => Options::new().channel(channel).expect("a channel name"),
            _ => Options::new(),
        },
        [mode, path] if mode == "fifo" => Options::new().fifo(path),
        _ => {
            eprintln!("usage: vm_logger socket [CHANNEL] | fifo PATH");
            std::process::exit(2);
        }
    };
    // A refused or absent target must fail the test, not pass through stderr.
    let (layer, guard) = TimberfsLayer::new(options.fallback(Fallback::Hold));
    let subscriber = tracing_subscriber::registry().with(layer);
    tracing::subscriber::set_global_default(subscriber).expect("one subscriber");

    let span = tracing::info_span!("checkout", shop = "web");
    let _in = span.enter();
    tracing::info!(order = 42, customer = "ann", "order placed");
    tracing::warn!("low stock");
    std::thread::sleep(Duration::from_secs(1));
    drop(guard);
}
