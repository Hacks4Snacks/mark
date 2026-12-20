use anyhow::Result;

use mark_rs::config::Config;
use mark_rs::mcp::McpServer;

fn main() -> Result<()> {
    let cfg = Config::from_env()?;
    let server = McpServer::new(cfg)?;
    server.serve_stdio()
}
