use anyhow::Result;

use mark::config::Config;
use mark::mcp::McpServer;

fn main() -> Result<()> {
    let cfg = Config::from_env()?;
    let server = McpServer::new(cfg)?;
    server.serve_stdio()
}
