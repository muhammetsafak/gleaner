//! Gleaner core: configuration, platform paths, the SQLite database with its migrations,
//! secret storage and HTML sanitization. Everything else builds on these.

pub mod config;
pub mod db;
pub mod error;
pub mod paths;
pub mod sanitize;
pub mod secrets;

pub use config::Config;
pub use db::Database;
pub use error::{Error, Result};
pub use paths::AppPaths;
pub use secrets::Secrets;
