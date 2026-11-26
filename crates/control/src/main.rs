// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! petard control process — Phase 2 MCP + ptrace + IR + human review surface.

mod debug;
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

#[derive(Parser, Debug)]
#[command(name = "petard-control", about = "petard Phase 2 control process (MCP + ptrace + IR + review)")]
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

    let state = Arc::new(Mutex::new(AppState::new(cli.workspace.clone(), cli.review.clone())));
    tracing::info!(
        workspace = %cli.workspace.display(),
        review = %cli.review.display(),
        "petard-control starting"
    );

    match cli.transport {
        Transport::Tcp => serve_tcp(&cli.bind, state).await?,
        Transport::Stdio => serve_stdio(state).await?,
    }
    Ok(())
}
