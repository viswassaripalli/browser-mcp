mod server;
mod browser;
mod collectors;
mod snapshot;
mod mov;



use rmcp::ServiceExt; // trait providing .serve()
use server::BrowserMcp;
use std::io;
use browser::BrowserState;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // stdout is the MCP protocol; logs must go to stderr.
    tracing_subscriber::fmt().with_writer(io::stderr).init();
    tracing::info!("starting");
    let url = std::env::var("BROWSER_URL").unwrap_or_else(|_| "http://127.0.0.1:9333".into());
    let browser = BrowserState::connect(&url).await?;
    BrowserMcp::new(browser)
        .serve(rmcp::transport::stdio())
        .await? // handshake done
        .waiting()
        .await?; // runs until client disconnects
    Ok(())
}
