// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! petard control process — MCP + ptrace + IR + live agent surface.

// The MCP tool schema list is one large `json!` literal.
#![recursion_limit = "256"]

mod beneath;
mod binary_id;
mod debug;
#[cfg(test)]
mod debug_tools_tests;
mod diff_engine;
mod disasm;
mod eval;
mod events;
mod git_base;
mod host_op;
mod host_routes;
#[cfg(test)]
mod human_routes_tests;
// Shared with petard-host and petard-ui (`#[path]`); only tests sign here.
#[cfg_attr(not(test), allow(dead_code))]
mod human_sig;
mod ir;
mod launch_env;
mod mcp;
mod memory;
mod op_focus;
mod project;
mod review;
mod sandbox_env;
mod sandbox_profile;
mod siginfo;
mod signals;
mod snapshot;
mod surface;
mod symbols;
mod syscall_decode;
mod syscalls;
mod target_input;
mod target_output;
mod text_guard;
mod threads;
mod tracer;
mod trigger;
mod value_render;

use anyhow::Result;
use clap::{Parser, ValueEnum};
use mcp::{serve_stdio, serve_tcp, AppState, McpCtx};
use std::path::PathBuf;
use std::sync::Arc;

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
#[command(
    name = "petard-control",
    about = "petard control process (MCP + ptrace + IR + live surface)"
)]
struct Cli {
    /// MCP transport
    #[arg(long, value_enum, default_value_t = Transport::Tcp)]
    transport: Transport,

    /// TCP bind address (when --transport tcp)
    #[arg(long, default_value = "0.0.0.0:7400")]
    bind: String,

    /// Surface HTTP + WebSocket API bind (native app, petard-host)
    #[arg(long, default_value = "0.0.0.0:7410")]
    surface_bind: String,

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
    // The host token is the only secret petard-control reads. Keep it, then take every
    // secret out of the environment so no target, git or trigger inherits one, and make
    // this process non-dumpable so the agent's shell (same uid) cannot read it from
    // /proc/<pid>/environ or /proc/<pid>/mem either (#772).
    let host_token = std::env::var("PETARD_HOST_TOKEN").ok();
    let sealed = sandbox_env::take_secrets_from_own_env().len();
    let dumpable = sandbox_env::deny_same_uid_inspection();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "petard_control=info".into()),
        )
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();
    tracer::start();
    std::fs::create_dir_all(&cli.workspace).ok();
    std::fs::create_dir_all(&cli.review).ok();

    let backend = std::env::var("PETARD_SANDBOX")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cli.sandbox_backend.as_str().to_string());

    let mut app = AppState::new(cli.workspace.clone(), cli.review.clone());
    app.session.ir.set_sandbox_backend(&backend);
    let memory = app.session.memory_view();
    memory.set_sandbox_backend(&backend);
    let bus = Arc::new(app.events.clone());
    // Human-only routes check the desktop app's signature against this key (#778). It is
    // not a secret, so the seal above leaves it in place.
    let human_key = std::env::var(human_sig::PUBKEY_ENV).ok();
    // The review view tells signed approvals from unsigned ones with the same key (#782).
    app.review.set_human_key(human_key.as_deref());
    let host_routes = Arc::new(
        host_routes::HostRoutes::new(app.session.interrupt_gate(), host_token)
            .with_human_key(human_key.as_deref()),
    );
    if let Err(e) = dumpable {
        tracing::warn!("could not make petard-control non-dumpable: {e}");
    }
    tracing::info!(
        secrets_removed = sealed,
        "secrets kept out of child environments"
    );
    let ctx = McpCtx::new(app);
    let state = Arc::clone(&ctx.state);
    tracing::info!(
        workspace = %cli.workspace.display(),
        review = %cli.review.display(),
        sandbox_backend = %backend,
        surface = %cli.surface_bind,
        "petard-control starting"
    );

    let surface_bind = cli.surface_bind.clone();
    let surface_bus = Arc::clone(&bus);
    let surface_review = cli.review.clone();
    let surface_state = Arc::clone(&state);
    tokio::spawn(async move {
        if let Err(e) = surface::serve_surface(
            &surface_bind,
            surface_bus,
            surface_review,
            surface_state,
            host_routes,
            memory,
            &backend,
        )
        .await
        {
            tracing::error!("surface server stopped: {e:#}");
        }
    });

    // However the serve loop ends, no `continue {trigger}` outlives petard-control: one
    // still running would have no reaper and no timeout left (#771).
    let _triggers = KillTriggersOnExit;
    match cli.transport {
        Transport::Tcp => serve_tcp(&cli.bind, ctx).await?,
        Transport::Stdio => serve_stdio(ctx).await?,
    }
    Ok(())
}

/// Kills the process group of every trigger still running when dropped, and gives
/// their reapers up to [`trigger::SHUTDOWN_WAIT`] to write the status files (#807).
struct KillTriggersOnExit;

impl Drop for KillTriggersOnExit {
    fn drop(&mut self) {
        let killed = trigger::shutdown(trigger::SHUTDOWN_WAIT);
        if !killed.is_empty() {
            tracing::info!(?killed, "killed running triggers at shutdown");
        }
    }
}
