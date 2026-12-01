pub mod types;
pub mod store;
pub mod codec;
pub mod avatars;
pub mod settings;
pub mod askpass;
pub mod git;
pub mod exec;
pub mod opener;
pub mod integrations;
pub(crate) mod encoding;
pub mod actions;
pub mod notice;
pub mod watcher;
pub(crate) mod sys;
pub mod session;
pub mod service;
pub mod projects;
pub mod project_tree;
pub(crate) mod review;
pub(crate) mod repo_state;
pub(crate) mod repo_config_file;
pub(crate) mod remote_config;
// Let unit tests reuse the same guarded fixtures as integration tests.
#[cfg(test)]
extern crate self as treering_core;
#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_common;
