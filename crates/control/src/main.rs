// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! petard control process — Phase 4 MCP + ptrace + IR + language/runtime depth.

mod debug;
mod eval;
mod ir;
mod mcp;
mod project;
mod snapshot;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use mcp::{serve_stdio, serve_tcp, AppState};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, ValueEnum)]
enum Transport {
    Tcp,
    Stdio,
}

#[derive(Debug, Clone, ValueEnum)]
enum SandboxBackend {
    Docker,
    StrongDocker,
    Firecracker,
}

impl SandboxBackend {
    fn as_str(&self) -> &'static str {
        match self {
            SandboxBackend::Docker => "docker",
            SandboxBackend::StrongDocker => "strong-docker",
            SandboxBackend::Firecracker => "firecracker",
        }
    }
}

#[derive(Parser, Debug)]
#[command(name = "petard-control", about = "petard Phase 4 control process (MCP + ptrace + IR + runtime)")]
struct Cli {
    /// MCP transport
    #[arg(long, value_enum, default_value_t = Transport::Tcp)]
    transport: Transport,

    /// TCP bind address (when --transport tcp)
    #[arg(long, default_value = "0.0.0.0:7400")]
    bind: String,

    /// Workspace directory mounted for agent/target files
    #[arg(long, default_value = "/workspace")]
    workspace: PathBuf,

    /// Human review / projection output directory
    #[arg(long, default_value = "/review")]
    review: PathBuf,

    /// Isolation backend label recorded in IR (docker | strong-docker | firecracker)
    #[arg(long, value_enum, default_value_t = SandboxBackend::Docker)]
    sandbox_backend: SandboxBackend,
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "petard_control=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    std::fs::create_dir_all(&cli.workspace).ok();
    std::fs::create_dir_all(&cli.review).ok();

    let backend = std::env::var("PETARD_SANDBOX")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cli.sandbox_backend.as_str().to_string());

    let mut app = AppState::new(cli.workspace.clone(), cli.review.clone());
    app.session.ir.set_sandbox_backend(&backend);
    let state = Arc::new(Mutex::new(app));
    tracing::info!(
        workspace = %cli.workspace.display(),
        review = %cli.review.display(),
        sandbox_backend = %backend,
        "petard-control starting"
    );

    match cli.transport {
        Transport::Tcp => serve_tcp(&cli.bind, state).await?,
        Transport::Stdio => serve_stdio(state).await?,
    }
    Ok(())
}
