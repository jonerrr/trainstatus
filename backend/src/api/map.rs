use axum::{Router, middleware::map_response, response::Response};
use http::{HeaderValue, StatusCode, header};
use tower_http::services::{ServeDir, ServeFile};

/// Serves the static PMTiles basemap and pre-generated SDF font glyphs without compression.
pub fn router(config: &crate::config::MapAssetsConfig) -> Router {
    let basemap = Router::new()
        .route_service("/basemap.pmtiles", ServeFile::new(&config.basemap_pmtiles))
        .layer(map_response(|response| {
            cache_control_if_success(response, "public, max-age=3600")
        }));
    let glyphs = Router::new()
        .nest_service("/glyphs", ServeDir::new(&config.glyphs_dir))
        .layer(map_response(|response| {
            cache_control_if_success(response, "public, max-age=86400")
        }));
    basemap.merge(glyphs)
}

async fn cache_control_if_success(mut response: Response, value: &'static str) -> Response {
    if response.status().is_success() || response.status() == StatusCode::NOT_MODIFIED {
        response
            .headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static(value));
    }
    response
}

#[cfg(test)]
#[path = "tests/map.rs"]
mod tests;
