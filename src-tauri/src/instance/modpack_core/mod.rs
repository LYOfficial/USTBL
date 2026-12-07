//! What modpack update and publish share: manifest rule and file key types,
//! the instance directory layout, the installed baseline and its stored base
//! copies, text handling, and the classification of local files against a
//! release. Nothing here depends on `modpack_update` or `modpack_publish`.

pub mod base_store;
pub mod baseline;
pub mod change_core;
pub mod defaults;
pub mod keys;
pub mod layout;
pub mod local_change;
pub mod local_scan;
pub mod merge;
pub mod published;
pub mod rules;
pub mod text;
pub mod text_diff;
