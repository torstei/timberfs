//! The timberfs store format and what a correct writer owes it, without the
//! intakes, the mount or the CLI. A program that writes stores starts at
//! [`writer`].

/// Compiles the README's example with the doctests.
#[cfg(doctest)]
#[doc = include_str!("../README.md")]
struct Readme;

pub mod bark;
pub mod cursor;
pub mod format;
pub mod grain;
pub mod note;
pub mod paths;
pub mod registry;
pub mod sap;
pub mod select;
pub mod store;
pub mod units;
pub mod writer;
