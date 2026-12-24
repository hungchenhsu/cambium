//! Shared operation layer for HTTP, MCP, and git policy.

pub mod backends;
pub mod deployment;
pub mod git_policy;
pub mod objects;
pub mod openapi;
pub mod requests;
pub mod secrets;
pub mod service;
pub mod transport;

pub mod lifecycle;

pub mod internal_copy;

pub mod compaction;
pub mod connect;

mod backups;
mod responses;
