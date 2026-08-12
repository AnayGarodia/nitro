mod daemon;

use clap::{Parser, Subcommand};
use nitro_core::protocol::ClientResponse;
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "nitro", about = "Beastly fast tests for AI coding agents")]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run tests impacted by the current changes, against a warm daemon.
    Run {
        #[arg(long)]
        verbose: bool,
        #[arg(long)]
        base_ref: Option<String>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Commands::Run { verbose, base_ref } => {
            let project_path = PathBuf::from(".");
            let response = daemon::run(&project_path, base_ref.as_deref(), verbose).await?;
            print_response(response, verbose);
        }
    }
    Ok(())
}

fn print_response(response: ClientResponse, verbose: bool) {
    match response {
        ClientResponse::RunResult(summary) => {
            if let Some(reason) = &summary.fallback_reason {
                println!("nitro: {reason}");
            }
            println!("{} selected, {} passed, {} failed", summary.selected, summary.passed, summary.failed);
            if summary.failed > 0 || verbose {
                for failure in &summary.failures {
                    println!("  FAIL {}", failure.id);
                    if verbose {
                        if let Some(detail) = &failure.failure_detail {
                            println!("{detail}");
                        }
                    }
                }
            }
            if summary.failed > 0 {
                std::process::exit(1);
            }
        }
        ClientResponse::Error { message } => {
            eprintln!("nitro: {message}");
            std::process::exit(1);
        }
    }
}
