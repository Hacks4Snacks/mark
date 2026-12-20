pub mod api;
pub mod ask;
pub mod attachments;
pub mod background;
pub mod collections;
pub mod config;
pub mod db;
pub mod embeddings;
pub mod enrich;
pub mod exporting;
pub mod ingest;
pub mod mcp;
pub mod model_pricing;
pub mod persist;
pub mod render;
pub mod repositories;
pub mod search;
pub mod sources;
pub mod uploads;
pub mod visibility;

pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}
