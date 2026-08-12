use anyhow::{Context, Result};
use nitro_core::protocol::{ClientRequest, ClientResponse};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

fn socket_path(project_path: &Path) -> PathBuf {
    project_path.join(".nitro").join("nitrod.sock")
}

/// Ensures a daemon is running for this project, starting one in the background if
/// not -- the first call in a session pays this cost once, every call after in the
/// same daemon lifetime is warm.
async fn ensure_daemon(project_path: &Path) -> Result<()> {
    let sock = socket_path(project_path);
    if UnixStream::connect(&sock).await.is_ok() {
        return Ok(());
    }

    Command::new("nitrod")
        .current_dir(project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to start nitrod -- is it installed and on PATH?")?;

    for _ in 0..50 {
        if UnixStream::connect(&sock).await.is_ok() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("nitrod did not become ready in time")
}

pub async fn run(
    project_path: &Path,
    base_ref: Option<&str>,
    verbose: bool,
) -> Result<ClientResponse> {
    ensure_daemon(project_path).await?;

    let mut stream = UnixStream::connect(socket_path(project_path)).await?;
    let request = ClientRequest::Run {
        project_path: project_path.to_string_lossy().to_string(),
        base_ref: base_ref.map(String::from),
        verbose,
    };
    let mut line = serde_json::to_string(&request)?;
    line.push('\n');
    stream.write_all(line.as_bytes()).await?;
    stream.shutdown().await?;

    let mut reader = BufReader::new(stream);
    let mut response_line = String::new();
    reader.read_line(&mut response_line).await?;
    Ok(serde_json::from_str(response_line.trim())?)
}
