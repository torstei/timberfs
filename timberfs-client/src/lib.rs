//! Write log entries to timberfs from a Rust program.
//!
//! timberfs reads one format from a producer: the `timberfs-records(5)`
//! stream. [`Writer`] speaks it over any [`std::io::Write`]: a unix socket,
//! a FIFO, a file. [`Client`] owns a connection to one of those on a
//! background thread, so logging never waits on the intake and never fails
//! the program. With the `tracing` feature, [`TimberfsLayer`] feeds a
//! `Client` from `tracing` events.

mod client;
mod level;
mod writer;

#[cfg(feature = "tracing")]
mod layer;

pub use client::{Client, Fallback, Options, Stats, Target, DEFAULT_SOCKET};
pub use level::{stamp, Level};
pub use writer::{check_channel, Writer};

#[cfg(feature = "tracing")]
pub use layer::{FlushGuard, TimberfsLayer};
