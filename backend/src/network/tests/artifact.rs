use super::*;

#[test]
fn exact_body_round_trips_across_independent_chunks() {
    let root = std::env::temp_dir().join(format!("catalog-parts-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let body = b"exact catalog bytes across boundaries";
    let ids = write_catalog_parts(&root, body, 7).unwrap();
    assert!(ids.len() > 1);
    let parts: Vec<CatalogPart> = read_blob_union(&root, &ids).unwrap();
    assert_eq!(
        parts
            .into_iter()
            .flat_map(|part| part.0)
            .collect::<Vec<_>>(),
        body
    );
    let _ = std::fs::remove_dir_all(&root);
}
