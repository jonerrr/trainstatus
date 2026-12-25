use super::router;
use crate::app::{LocalApplication, http_service};
use crate::config::{DEFAULT_API_PREFIX, MapAssetsConfig};
use crate::storage::store::Storage;
use crate::utils::clock::Clock;
use axum::body::{Body, to_bytes};
use http::{Request, StatusCode, header};
use std::path::{Path, PathBuf};
use tower::ServiceExt;

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        let path =
            std::env::temp_dir().join(format!("trainstatus-map-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&path).expect("create temp dir");
        Self(path)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn write_test_assets(root: &Path) -> MapAssetsConfig {
    let basemap_pmtiles = root.join("basemap.pmtiles");
    std::fs::write(&basemap_pmtiles, b"PMTiles-test-payload").expect("write pmtiles");

    let glyphs_dir = root.join("glyphs");
    let stack_dir = glyphs_dir.join("Transit Regular");
    std::fs::create_dir_all(&stack_dir).expect("create glyphs dir");
    std::fs::write(stack_dir.join("0-255.pbf"), b"glyph-pbf-bytes").expect("write glyph");

    MapAssetsConfig {
        basemap_pmtiles,
        glyphs_dir,
    }
}

#[tokio::test]
async fn serves_basemap_pmtiles_with_ranges_and_cache_control() {
    let dir = TempDir::new();
    let config = write_test_assets(dir.path());
    let app = router(&config);

    let full = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/basemap.pmtiles")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(full.status(), StatusCode::OK);
    assert_eq!(full.headers()[header::ACCEPT_RANGES], "bytes");
    assert_eq!(
        full.headers()[header::CACHE_CONTROL],
        "public, max-age=3600"
    );

    let ranged = app
        .oneshot(
            Request::builder()
                .uri("/basemap.pmtiles")
                .header(header::RANGE, "bytes=0-3")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ranged.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(ranged.headers()[header::CONTENT_RANGE], "bytes 0-3/20");
    assert_eq!(
        ranged.headers()[header::CACHE_CONTROL],
        "public, max-age=3600"
    );
    let body = to_bytes(ranged.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"PMTi");
}

#[tokio::test]
async fn serves_glyphs_and_returns_404_for_missing_assets() {
    let dir = TempDir::new();
    let config = write_test_assets(dir.path());
    let app = router(&config);

    let glyph = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/glyphs/Transit%20Regular/0-255.pbf")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(glyph.status(), StatusCode::OK);
    assert_eq!(
        glyph.headers()[header::CACHE_CONTROL],
        "public, max-age=86400"
    );
    let body = to_bytes(glyph.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"glyph-pbf-bytes");

    let missing = app
        .oneshot(
            Request::builder()
                .uri("/glyphs/Transit%20Regular/256-511.pbf")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert!(missing.headers().get(header::CACHE_CONTROL).is_none());
}

#[tokio::test]
async fn http_service_bypasses_compression_for_map_assets() {
    let dir = TempDir::new();
    let storage_dir = dir.path().join("storage");
    let assets_dir = dir.path().join("assets");
    std::fs::create_dir_all(&assets_dir).expect("create assets dir");
    let config = write_test_assets(&assets_dir);

    let storage = Storage::open(&storage_dir).expect("open storage");
    let local = LocalApplication::open(storage, Clock::System, config, None).expect("open app");

    let response = http_service(local.state, DEFAULT_API_PREFIX)
        .oneshot(
            Request::builder()
                .uri("/api/map/basemap.pmtiles")
                .header(header::RANGE, "bytes=0-3")
                .header(header::ACCEPT_ENCODING, "gzip")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(response.headers().get(header::CONTENT_ENCODING).is_none());
    assert_eq!(response.headers()[header::CONTENT_RANGE], "bytes 0-3/20");
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&body[..], b"PMTi");
}
