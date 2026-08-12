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
    /// Run the benchmark harness against a fixture repo.
    Bench {
        #[arg(long)]
        repo_dir: PathBuf,
        #[arg(long, default_value_t = 20)]
        invocations: u32,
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
        Commands::Bench {
            repo_dir,
            invocations,
        } => {
            let status = run_bench(&repo_dir, invocations)?;
            std::process::exit(status.code().unwrap_or(1));
        }
    }
    Ok(())
}

/// Shells out to the benchmark harness. Its "nitro" arm runs `nitro run`
/// as a subprocess (which itself spawns `nitrod`, also resolved via PATH --
/// see daemon.rs's `Command::new("nitrod")`), and both are resolved via
/// PATH lookup, not an absolute path. Verified empirically: neither `nitro`
/// nor `nitrod` is on this machine's ambient PATH (only the `cargo build`
/// output directory has them), so without this, the "nitro" arm would
/// silently fail to find the binary and the whole benchmark would report a
/// meaningless comparison -- not a loud error, since `time_command` in
/// session_simulator.py runs with `check=False`. Fix: prepend the directory
/// containing *this* running binary (i.e. wherever the user's `nitro bench`
/// invocation was actually built to, debug or release, whichever they ran)
/// to the child's PATH, so the nested `nitro run` / `nitrod` calls resolve
/// to the same build without hardcoding a profile.
fn run_bench(
    repo_dir: &std::path::Path,
    invocations: u32,
) -> anyhow::Result<std::process::ExitStatus> {
    let mut cmd = std::process::Command::new("python3");
    cmd.arg(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../bench/speed/session_simulator.py"
    ))
    .arg("--repo-dir")
    .arg(repo_dir)
    .arg("--invocations")
    .arg(invocations.to_string());

    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin_dir) = exe.parent() {
            let existing = std::env::var_os("PATH").unwrap_or_default();
            let mut paths = vec![bin_dir.to_path_buf()];
            paths.extend(std::env::split_paths(&existing));
            if let Ok(new_path) = std::env::join_paths(paths) {
                cmd.env("PATH", new_path);
            }
        }
    }

    Ok(cmd.status()?)
}

fn print_response(response: ClientResponse, verbose: bool) {
    match response {
        ClientResponse::RunResult(summary) => {
            if let Some(reason) = &summary.fallback_reason {
                println!("nitro: {reason}");
            }
            println!(
                "{} selected, {} passed, {} failed",
                summary.selected, summary.passed, summary.failed
            );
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
