//! SSH connections and file transfers for Payam.
//!
//! This crate contains no user interface code. It drives the system's `ssh`
//! program, so the user's SSH configuration, agent, hardware keys and known
//! hosts work as they do in a terminal.

mod connection;
mod error;
mod listing;

pub use connection::{ConnectOptions, Connection};
pub use error::Error;
pub use listing::{Entry, FileKind, SftpSession};
