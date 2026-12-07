//! timberfs as a library: the store, the read path, and the entry
//! machinery shared by the `timberfs` and `timbergrep` binaries. The
//! binaries stay thin; the transport between them is the record stream
//! (timberfs-records(5)), not this crate. A program of its own that writes
//! stores links `timberfs-core`, which this crate re-exports.

pub use timberfs_core::warning;
pub use timberfs_core::{bark, cursor, format, grain, note, registry, sap, store, writer};

pub mod append;
pub mod consumer;
pub mod entry;
pub mod export;
pub mod feed;
pub mod file_intake;
pub mod follow;
pub mod follower;
pub mod forest;
pub mod forward;
pub mod frame;
pub mod frames;
pub mod fs;
pub mod grep;
pub mod import;
pub mod incus;
pub mod incus_intake;
pub mod intake;
pub mod limits;
pub mod list;
pub mod live;
pub mod otlp;
pub mod otlp_intake;
pub mod protobuf;
pub mod query;
pub mod querydoc;
pub mod receive;
pub mod records;
pub mod rotate;
pub mod select;
pub mod serve;
pub mod ship;
pub mod sink;
pub mod socket_intake;
pub mod store_json;
pub mod tally;
