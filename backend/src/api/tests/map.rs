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

#[tokio::test]
async fn http_service_health_openapi_weak_etag_and_shapes_validation() {
    let dir = TempDir::new();
    let storage_dir = dir.path().join("storage");
    let assets_dir = dir.path().join("assets");
    std::fs::create_dir_all(&assets_dir).unwrap();
    let config = write_test_assets(&assets_dir);
    let storage = Storage::open(&storage_dir).unwrap();
    let local = LocalApplication::open(storage, Clock::System, config, None).unwrap();
    let readiness = local.state.readiness.clone();
    let service = http_service(local.state, DEFAULT_API_PREFIX);

    let live = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health/live")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(live.status(), StatusCode::OK);
    assert_eq!(live.headers()[header::CACHE_CONTROL], "no-store");

    let live_trailing = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health/live/")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(live_trailing.status(), StatusCode::OK);
    assert_eq!(live_trailing.headers()[header::CACHE_CONTROL], "no-store");

    let ready = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(ready.status(), StatusCode::OK);
    assert_eq!(ready.headers()[header::CACHE_CONTROL], "no-store");

    readiness.mark_shutting_down();
    let draining = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/health/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(draining.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(draining.headers()[header::CACHE_CONTROL], "no-store");

    let openapi = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/openapi.json")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(openapi.status(), StatusCode::OK);
    assert_eq!(openapi.headers()[header::CONTENT_TYPE], "application/json");
    let openapi_bytes = to_bytes(openapi.into_body(), usize::MAX).await.unwrap();
    let spec: serde_json::Value = serde_json::from_slice(&openapi_bytes).unwrap();
    assert!(spec.get("openapi").is_some());
    assert!(spec["paths"]["/api/v1/health/live"].is_object());
    assert!(spec["paths"]["/api/v1/health/ready"].is_object());

    let bad_hex = service
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/shapes/mta_bus?keys=not-hex")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_hex.status(), StatusCode::BAD_REQUEST);

    let too_many_keys = (0..501)
        .map(|i| format!("{i:064x}"))
        .collect::<Vec<_>>()
        .join(",");
    let oversized = service
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/shapes/mta_bus?keys={too_many_keys}"))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::BAD_REQUEST);

    let mut headers = http::HeaderMap::new();
    let hash = "abc123";
    let resp = crate::api::extract::etag_json_response(
        &headers,
        bytes::Bytes::from_static(b"{}"),
        hash,
        "no-cache",
    );
    assert_eq!(resp.headers()[header::ETAG], "W/\"abc123\"");
    headers.insert(header::IF_NONE_MATCH, "W/\"abc123\"".parse().unwrap());
    let not_modified = crate::api::extract::etag_json_response(
        &headers,
        bytes::Bytes::from_static(b"{}"),
        hash,
        "no-cache",
    );
    assert_eq!(not_modified.status(), StatusCode::NOT_MODIFIED);
    assert_eq!(not_modified.headers()[header::ETAG], "W/\"abc123\"");
    assert_eq!(not_modified.headers()[header::VARY], "Accept-Encoding");
    assert!(!crate::api::extract::etag_matches(
        &{
            let mut h = http::HeaderMap::new();
            h.insert(header::IF_NONE_MATCH, "W/W/\"abc123\"".parse().unwrap());
            h
        },
        hash,
    ));
}

#[test]
fn api_alert_prefers_english_plain_over_non_english_html() {
    use crate::alerts::types::{
        Alert, AlertData, AlertDetails, AlertFormat, AlertId, AlertSection, AlertTranslation,
    };
    use crate::source::Source;

    let now = jiff::Timestamp::from_second(1_780_000_000).unwrap();
    let alert = Alert {
        details: AlertDetails {
            id: AlertId::new(Source::NjtBus, "lang", Some(now)),
            original_id: "lang".into(),
            created_at: Some(now),
            updated_at: now,
            recorded_at: now,
            translations: vec![
                AlertTranslation {
                    section: AlertSection::Header,
                    format: AlertFormat::Html,
                    language: "es".into(),
                    text: "<p>Hola</p>".into(),
                },
                AlertTranslation {
                    section: AlertSection::Header,
                    format: AlertFormat::Plain,
                    language: "en".into(),
                    text: "Hello".into(),
                },
            ],
            active_periods: vec![],
            entities: vec![],
        },
        data: AlertData::NjtBus,
    };
    let api = crate::api::dto::alerts::ApiAlert::from(&alert);
    let header = api.header.expect("header selected");
    assert_eq!(header.text, "Hello");
    assert!(!header.html);
    assert!(api.description.is_none());
}

#[test]
fn encoded_shape_round_trips_delta_quantized_coords_and_monotonic_distances() {
    use crate::api::dto::shapes::{EncodedShape, encode_shape, encode_shapes_response};
    use crate::source::Source;
    use crate::trajectory::types::TrajectoryShape;
    use std::collections::BTreeMap;

    let shape = TrajectoryShape {
        key: "a".repeat(64),
        positions: vec![
            [-74.0000001, 40.7000002],
            [-73.995, 40.705],
            [-73.99, 40.71],
        ],
        distances_m: vec![0.0, 695.1234, 1390.5678],
    };
    let encoded = EncodedShape::from(&shape);
    assert_eq!(encoded.coords_e7.len(), 6);
    assert_eq!(encoded.distances_mm.len(), 3);
    assert_eq!(encoded.distances_mm[0], 0);
    assert!(encoded.distances_mm[1] > 0 && encoded.distances_mm[2] > 0);

    let mut lon_e7 = 0_i64;
    let mut lat_e7 = 0_i64;
    for (i, &[orig_lon, orig_lat]) in shape.positions.iter().enumerate() {
        lon_e7 += encoded.coords_e7[i * 2];
        lat_e7 += encoded.coords_e7[i * 2 + 1];
        assert!((lon_e7 as f64 / 1e7 - orig_lon).abs() <= 1e-7);
        assert!((lat_e7 as f64 / 1e7 - orig_lat).abs() <= 1e-7);
    }
    let mut mm = 0_u64;
    for (i, &orig_d) in shape.distances_m.iter().enumerate() {
        mm += encoded.distances_mm[i];
        assert!((mm as f64 / 1e3 - orig_d).abs() <= 1e-3);
    }

    let block = encode_shape(&shape).unwrap();
    let mut map = BTreeMap::new();
    map.insert(shape.key.clone(), block);
    let spliced = encode_shapes_response(Source::MtaBus, &map).unwrap();
    let decoded: crate::api::dto::shapes::ShapesResponse =
        serde_json::from_slice(&spliced).unwrap();
    assert_eq!(decoded.source, Source::MtaBus);
    assert_eq!(decoded.shapes[&shape.key].coords_e7, encoded.coords_e7);
    assert_eq!(
        decoded.shapes[&shape.key].distances_mm,
        encoded.distances_mm
    );
}
