//! minidb storage engine.
//!
//! Milestone 1: an in-memory key-value store.
//! Later milestones add a write-ahead log, SSTables, compaction and bloom
//! filters behind this same API, so keep the public methods stable.

mod db;

pub use db::Db;
