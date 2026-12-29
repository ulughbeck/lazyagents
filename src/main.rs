mod acp;
mod chat;
mod config;
mod harness;
mod markdown;
mod mcp;
mod permissions;
mod progress;
mod prompts;
mod runtime;
mod sensitive;
mod session;
mod terminal;
mod wizard;

use std::path::PathBuf;

use anyhow::{bail, Result};
use clap::{Args, CommandFactory, Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Create an agent in the current folder.
    Init,
    /// Chat with the agent in the current folder.
    Chat(ChatArgs),
    /// Repair the runtime files for the agent in the current folder.
    Repair,
    /// Serve this agent's memory, session history and skills over MCP stdio.
    Mcp {
        #[arg(long, default_value = ".")]
        agent: PathBuf,
        #[arg(long, hide = true)]
        approval: Option<PathBuf>,
    },
}

#[derive(Args)]
struct ChatArgs {
    /// Pick a previous session, or resume by ID or name.
    #[arg(short, long, num_args = 0..=1)]
    resume: Option<Option<String>>,
    /// Use this harness for the conversation, even if the previous one is unavailable.
    #[arg(long)]
    harness: Option<String>,
}

fn main() {
    let token = terminal::resume::take_token();
    let cli = Cli::parse();
    // Each MCP child serves a single stdio client. Chat runs on the main thread and needs one
    // worker, which keeps reading adapter output while a prompt blocks. Avoid a worker per CPU.
    let mut runtime = if matches!(cli.command, Some(Command::Mcp { .. })) {
        tokio::runtime::Builder::new_current_thread()
    } else {
        tokio::runtime::Builder::new_multi_thread()
    };
    if let Err(error) = runtime
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(anyhow::Error::from)
        .and_then(|rt| rt.block_on(run(cli, token)))
    {
        eprintln!("error: {error:#}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli, token: Option<String>) -> Result<()> {
    inquire::set_global_render_config(prompts::theme());
    match cli.command {
        Some(Command::Init) => wizard::run(std::env::current_dir()?).await,
        Some(Command::Chat(args)) => {
            let root = current_agent_root()?;
            chat::run(root, args.resume, args.harness, token).await
        }
        Some(Command::Mcp { agent, approval }) => mcp::serve(&agent, approval).await,
        Some(Command::Repair) => repair().await,
        None => {
            Cli::command().print_help()?;
            println!();
            Ok(())
        }
    }
}

async fn repair() -> Result<()> {
    let root = current_agent_root()?;
    let config = config::AgentConfig::load(&root)?;
    let selected = harness::get(&config.harness)?;
    runtime::require_runtime(selected)?;
    match runtime::adapters::repair(selected).await? {
        Some(version) => println!("{} adapter {version} is ready.", selected.display_name()),
        None => println!("{} runtime files are ready.", selected.display_name()),
    }
    Ok(())
}

fn current_agent_root() -> Result<PathBuf> {
    let current = std::env::current_dir()?;
    if current.join(config::STATE_DIR).is_dir() {
        return Ok(current);
    }

    bail!("no agent found in the current folder; run `lazyagents init` first")
}
