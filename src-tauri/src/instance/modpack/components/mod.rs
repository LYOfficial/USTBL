//! Component resolution is shared by instance restore and embedded runtimes.
pub mod files;
mod prism;
mod resolve;
pub mod snapshot;

pub use resolve::ResolvedProfile;
