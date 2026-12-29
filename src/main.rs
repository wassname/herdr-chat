mod guard;
mod md;
mod send;
mod tui;

use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(name = "herdr-chat", about = "Safer Herdr peer messaging and IRC/Matrix-style TUI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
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
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let res = match cli.command {
        Command::Send(args) => send::run(args),
        Command::Tui { log, demo } => tui::run(log, demo),
    };
    match res {
        Ok(code) => code,
        Err(msg) => {
            eprintln!("{msg}");
            ExitCode::FAILURE
        }
    }
}
