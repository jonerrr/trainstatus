use crate::source::Source;
use bytes::Bytes;
use std::sync::Arc;

pub type CatalogEncoder = fn(
    Source,
    &[super::types::route::Route],
    &[super::types::stop::Stop],
) -> anyhow::Result<CatalogResponse>;

/// Exact catalog bytes prepared with the network transaction.
#[derive(Debug, Clone)]
pub struct CatalogResponse {
    pub body: Bytes,
    pub etag: String,
}

impl CatalogResponse {
    pub fn new(body: Bytes) -> Self {
        let etag = blake3::hash(&body).to_hex().to_string();
        Self { body, etag }
    }
}

#[derive(Clone)]
pub struct CatalogReader {
    index: crate::network::index::NetworkIndex,
}

impl CatalogReader {
    pub fn new(index: crate::network::index::NetworkIndex) -> Self {
        Self { index }
    }
    pub fn is_initialized(&self, source: Source) -> bool {
        self.index.get(source).is_some()
    }
    pub async fn response(&self, source: Source) -> Option<Arc<CatalogResponse>> {
        self.index
            .get(source)
            .and_then(|revision| revision.catalog.clone())
    }
}
