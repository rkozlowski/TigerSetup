//! Typed resources. Each module knows how to describe its desired state,
//! inspect its target, and perform one kind of Windows mutation. The
//! journaling around those steps lives in the transaction executor, so a
//! resource never decides what is durable — it only performs the mutation
//! it is asked for.

pub mod completion;
pub mod directory;
pub mod environment;
pub mod file;
pub mod firewall;
pub mod integration;
pub mod path;
pub mod predicate;
pub mod profile;
pub mod registration;
pub mod registry;
pub mod service;
pub mod shortcut;
