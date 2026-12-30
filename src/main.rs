mod guard;
mod send;
mod tui;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

const SKILL_MD: &str = include_str!("../skills/herdr-chat/SKILL.md");

#[derive(Parser)]
#[command(
    name = "herdr-chat",
    version,
    about = "Safer Herdr peer messaging and IRC/Matrix-style TUI"
)]
struct Cli {
    /// Print the bundled agent skill file (SKILL.md) and exit
    #[arg(long)]
    skill: bool,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List live Herdr agent panes with names, models, harness, status, and cwd
    #[command(visible_alias = "list")]
    Peers(send::PeersArgs),
    /// Send a peer message safely to a live Herdr agent pane
    Send(send::SendArgs),
    /// Open the IRC/Matrix-style peer chat viewer
    Tui {
        /// Path to peer-chat.jsonl (defaults to $HERDR_PEER_CHAT_LOG or ~/.local/state/herdr/peer-chat.jsonl)
        #[arg(long)]
        log: Option<PathBuf>,
        /// Show sample messages without touching live panes
        #[arg(long)]
        demo: bool,
    },
    /// Toggle the Peer Chat plugin pane in Herdr (open / focus / close)
    Open {
        /// Open in its own tab instead of a split pane
        #[arg(long)]
        tab: bool,
    },
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.skill {
        print!("{SKILL_MD}");
        return ExitCode::SUCCESS;
    }
    let Some(cmd) = cli.command else {
        eprintln!("Usage: herdr-chat <peers|send|tui|open|--skill> (try --help)");
        return ExitCode::from(2);
    };
    let res = match cmd {
        Command::Peers(args) => send::run_peers(args),
        Command::Send(args) => send::run(args),
        Command::Tui { log, demo } => tui::run(log, demo),
        Command::Open { tab } => send::toggle_pane(tab),
    };
    match res {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}
