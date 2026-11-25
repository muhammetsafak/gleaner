//! Gleaner: a local service that triages mail and condenses RSS feeds into a morning brief.
//!
//! The binary is a thin wrapper around [`cli::run`]; everything lives in this library so
//! integration tests can import it.

pub mod cli;
pub mod scheduler;
pub mod service;
pub mod web;
