//! Single-user server, SSH transport, terminal client and outbound workers.
mod client;
mod server;
mod wire;
mod worker;

pub use client::{connect, control};
pub use server::serve;
pub use wire::bridge;
pub use worker::{dispatch, worker, Workers};

use clap::{Args, Subcommand};
use serde::{Deserialize, Serialize};

#[derive(Debug, Args)]
pub struct Connect {
    /// SSH destination (e.g. my-host). Omit for a local server.
    pub host: Option<String>,
    /// Path to mbs on the SSH host (no spaces)
    #[arg(long)]
    pub remote_bin: Option<String>,
    /// Resume this server room by ID or unambiguous prefix
    #[arg(short, long, conflicts_with = "new")]
    pub room: Option<String>,
    /// Create a new room instead of opening the latest
    #[arg(long)]
    pub new: bool,
    #[command(flatten)]
    pub spec: Spec,
}

#[derive(Debug, Default, Clone, Args, Serialize, Deserialize)]
pub struct Spec {
    /// Comma-separated [alias=]provider[@worker], e.g. codex,review=agy@mac
    #[arg(long)]
    pub agents: Option<String>,
    /// Working directory on the server, defaults to its launch directory
    #[arg(short = 'C', long)]
    pub cwd: Option<String>,
}

#[derive(Debug, Args, Clone)]
pub struct Endpoint {
    /// SSH destination. Omit to use a local server.
    #[arg(long)]
    pub host: Option<String>,
    /// Path to mbs on the SSH host (no spaces)
    #[arg(long, requires = "host")]
    pub remote_bin: Option<String>,
}

#[derive(Debug, Args)]
pub struct Control {
    #[command(flatten)]
    endpoint: Endpoint,
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// List server rooms, most recently active first
    List,
    /// List connected workers and their execution directories
    Workers,
    /// Create a room and print its ID
    New(Spec),
    /// Show a snapshot including active replies as JSON
    Show { room: String },
    /// Submit a message or a slash command, then detach
    Send { room: String, message: String },
    /// Stop after the current discussion speaker, or cancel an ordinary turn
    Stop {
        room: String,
        /// Cancel the current speaker immediately
        #[arg(long)]
        now: bool,
    },
}

#[derive(Debug, Args)]
pub struct Worker {
    /// Stable name for this computer and project, e.g. mac
    name: String,
    #[command(flatten)]
    endpoint: Endpoint,
    /// Local project directory used for all turns on this worker
    #[arg(short = 'C', long, default_value = ".")]
    cwd: String,
    /// Native CLIs to offer. Defaults to installed native CLIs.
    #[arg(long, value_delimiter = ',')]
    agents: Vec<String>,
    /// Refuse turns above this permission (ro or workspace)
    #[arg(long, default_value = "ro", value_parser = ["ro","workspace"])]
    max_perm: String,
}
