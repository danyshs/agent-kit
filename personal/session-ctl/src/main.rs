//! Single-binary entrypoint for Session Control (daemon, mcp, hook, shim, cli).

mod adapter;
mod audit;
mod cli;
mod coordinator;
mod coordinator_leases;
mod coordinator_ops;
mod coordinator_ticks;
mod hook;
mod ipc;
mod mcp;
mod model;
mod pixel_meta;
mod probe;
mod schema;
mod shim;
#[cfg(test)]
mod tests;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand, ValueEnum};

use crate::cli::CliAction;
use crate::hook::HookEvent;
use crate::model::{default_state_dir, expand_tilde};
use crate::shim::SUPPORTED_SHIM_TOOLS;

#[derive(Debug, Parser)]
#[command(name = "session-ctl", version, about = "Session Control (Rust)")]
struct Args {
    /// Override state directory (default ~/.local/state/session-ctl).
    #[arg(long, global = true)]
    state_dir: Option<PathBuf>,
    /// Override plugin root directory containing assets/ and presets/.
    #[arg(long, global = true)]
    plugin_root: Option<PathBuf>,
    #[command(subcommand)]
    command: TopCommand,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum HookEventArg {
    Pretool,
    Preinv,
    Stop,
}

impl From<HookEventArg> for HookEvent {
    fn from(arg: HookEventArg) -> Self {
        match arg {
            HookEventArg::Pretool => Self::Pretool,
            HookEventArg::Preinv => Self::Preinv,
            HookEventArg::Stop => Self::Stop,
        }
    }
}

#[derive(Debug, Subcommand)]
enum TopCommand {
    /// Run the single-writer coordinator daemon over daemon.sock.
    Daemon,
    /// Run the stateless MCP App stdio server.
    Mcp,
    /// Run an Antigravity lifecycle hook (pretool, preinv, stop).
    Hook {
        #[arg(long, value_enum)]
        event: HookEventArg,
    },
    /// Run as a fail-closed PATH hardware shim.
    Shim {
        tool: String,
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
    /// Run thin CLI commands against daemon.sock.
    Cli {
        #[command(subcommand)]
        action: CliAction,
    },
}

fn infer_plugin_root(explicit: Option<PathBuf>) -> PathBuf {
    if let Some(dir) = explicit {
        return expand_tilde(&dir.to_string_lossy());
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(parent) = exe.parent()
        && let Some(root) = parent.parent()
    {
        return root.to_path_buf();
    }
    PathBuf::from(".")
}

fn resolve_state_dir(explicit: Option<PathBuf>) -> PathBuf {
    match explicit {
        Some(dir) => expand_tilde(&dir.to_string_lossy()),
        None => default_state_dir(),
    }
}

fn exit_code_from_i32(code: i32) -> ExitCode {
    u8::try_from(code).map_or(ExitCode::FAILURE, ExitCode::from)
}

fn maybe_run_symlink_shim() -> Option<i32> {
    let mut raw_args = std::env::args();
    let argv0 = raw_args.next()?;
    let base = Path::new(&argv0).file_name()?.to_str()?;
    if SUPPORTED_SHIM_TOOLS.contains(&base) {
        let rest: Vec<String> = raw_args.collect();
        let state_dir = default_state_dir();
        return Some(shim::run_shim(base, &rest, &state_dir));
    }
    None
}

fn main() -> ExitCode {
    if let Some(code) = maybe_run_symlink_shim() {
        return exit_code_from_i32(code);
    }
    let parsed = Args::parse();
    let state_dir = resolve_state_dir(parsed.state_dir);
    let plugin_root = infer_plugin_root(parsed.plugin_root);

    let code = match parsed.command {
        TopCommand::Daemon => match coordinator_ticks::run_daemon(&state_dir, plugin_root) {
            Ok(rc) => rc,
            Err(err) => {
                eprintln!("session-ctl daemon error: {err}");
                1
            }
        },
        TopCommand::Mcp => match mcp::run_mcp(&state_dir, &plugin_root) {
            Ok(rc) => rc,
            Err(err) => {
                eprintln!("session-ctl mcp error: {err}");
                1
            }
        },
        TopCommand::Hook { event } => match hook::run_hook(event.into(), &state_dir) {
            Ok(rc) => rc,
            Err(err) => {
                eprintln!("session-ctl hook error: {err}");
                1
            }
        },
        TopCommand::Shim { tool, args } => shim::run_shim(&tool, &args, &state_dir),
        TopCommand::Cli { action } => cli::run_cli(&action, &state_dir),
    };
    exit_code_from_i32(code)
}
