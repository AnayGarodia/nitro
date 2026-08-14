use nitro_core::socket::check_socket_path_length;
use nitrod::server;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // The one flag people try on a bare daemon binary. Without this,
    // `nitrod --version` silently STARTED a daemon in the cwd (user report).
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("nitrod {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    let socket_path = std::env::current_dir()?.join(".nitro").join("nitrod.sock");

    // Checked here too, not only in `nitro-cli`'s preflight before it spawns
    // us: something can start `nitrod` directly without going through the
    // CLI at all (a test harness, a user running the binary by hand), and
    // that path must get the same clear, actionable error instead of the
    // OS's bare `path must be shorter than SUN_LEN`. Kept before the
    // "listening on" message below on purpose -- printing that we're
    // listening and then immediately failing to would be its own small
    // diagnosability bug.
    if let Err(message) = check_socket_path_length(&socket_path) {
        anyhow::bail!(message);
    }

    println!("nitrod listening on {}", socket_path.display());
    server::serve(&socket_path).await
}
