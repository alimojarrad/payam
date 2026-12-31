//! SSH connections and file transfers for Payam.
//!
//! This crate contains no user interface code. It drives the system's `ssh`
//! program, so the user's SSH configuration, agent, hardware keys and known
//! hosts work as they do in a terminal.

mod changes;
mod connection;
mod docker;
mod error;
mod hosts;
mod listing;
pub mod local;
mod place;
mod prompt;
mod queue;
mod resources;
mod shell;
mod striped;
mod transfer;

pub use connection::{ConnectOptions, Connection, DEFAULT_CONNECT_TIMEOUT};
pub use docker::{Container, ContainerAction, ContainerState};
pub use error::Error;
pub use hosts::{HostSettings, configured_hosts, read_host, remove_host, save_host};
pub use listing::{Entry, FileKind, SftpSession};
pub use prompt::{Password, Prompt, PromptHandler, PromptKind, run_prompt_helper};
pub use queue::{Direction, Failure, JobId, JobState, JobStatus, Queue, SharedConnection};
pub use resources::{Disk, Process, ResourceMonitor, Resources, Space};
pub use transfer::{OnConflict, Outcome, Progress, TransferOptions, Warning};
