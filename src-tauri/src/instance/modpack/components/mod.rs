//! Component resolution is shared by instance restore and embedded runtimes.
pub mod files;
mod resolve;
pub mod snapshot;

pub use resolve::ResolvedProfile;
