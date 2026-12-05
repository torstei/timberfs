//! timberfs as a library: the store, the read path, and the entry
//! machinery shared by the `timberfs` and `timbergrep` binaries. The
//! binaries stay thin; the transport between them is the record stream
//! (timberfs-records(5)), not this crate. A program of its own that writes
//! stores links [`writer`].

pub mod append;
pub mod bark;
pub mod consumer;
pub mod cursor;
pub mod entry;
pub mod export;
pub mod feed;
pub mod file_intake;
pub mod follow;
pub mod follower;
pub mod forest;
pub mod format;
pub mod forward;
pub mod frame;
pub mod frames;
pub mod fs;
pub mod grain;
pub mod grep;
pub mod import;
pub mod incus;
pub mod incus_intake;
pub mod intake;
pub mod limits;
pub mod list;
pub mod live;
pub mod note;
pub mod otlp;
pub mod otlp_intake;
pub mod protobuf;
pub mod query;
pub mod querydoc;
pub mod receive;
pub mod records;
pub mod registry;
pub mod rotate;
pub mod sap;
pub mod select;
pub mod serve;
pub mod ship;
pub mod sink;
pub mod store;
pub mod store_json;
pub mod tally;
pub mod writer;
