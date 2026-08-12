mod persist;
mod server;
mod worker;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let socket_path = std::env::current_dir()?.join(".nitro").join("nitrod.sock");
    println!("nitrod listening on {}", socket_path.display());
    server::serve(&socket_path).await
}
