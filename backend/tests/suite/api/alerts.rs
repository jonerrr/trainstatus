use crate::support::{TestContext, app_state_from_owners, test_owners};
use axum_test::TestServer;
use backend::alerts::types::AlertId;
use backend::alerts::types::{
    ActivePeriod, AffectedEntity, AlertCollection, AlertDetails, AlertFormat, AlertSection,
    AlertTranslation, MtaAlert, MtaAlertData,
};
use backend::source::Source;
use backend::utils::clock::Clock;
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};

#[tokio::test]
async fn alerts_project_owned_collections_with_unix_seconds() {
    let ctx = TestContext::new();
    let storage = ctx.storage();
    let owners = test_owners(storage.clone(), Clock::System);
    let dataset = crate::support::mta_bus_dataset();
    let route_id = dataset.routes[0].id.clone();
    let stop_id = dataset.stops[0].id.clone();
    owners.network.persist(dataset).await.unwrap();
    let now = jiff::Timestamp::from_second(Timestamp::now().as_second()).unwrap();
    let start = now - SignedDuration::from_hours(2);
    let alert_id = AlertId::new(Source::MtaBus, "projection", Some(start));
    let mut alert = MtaAlert {
        details: AlertDetails {
            id: alert_id,
            original_id: "projection".into(),
            created_at: Some(start),
            updated_at: now,
            recorded_at: now,
            translations: vec![
                AlertTranslation {
                    section: AlertSection::Header,
                    format: AlertFormat::Plain,
                    language: "en".into(),
                    text: "Plain English".into(),
                },
                AlertTranslation {
                    section: AlertSection::Header,
                    format: AlertFormat::Html,
                    language: "es".into(),
                    text: "HTML Spanish".into(),
                },
                AlertTranslation {
                    section: AlertSection::Header,
                    format: AlertFormat::Html,
                    language: "en".into(),
                    text: "HTML English".into(),
                },
                AlertTranslation {
                    section: AlertSection::Description,
                    format: AlertFormat::Plain,
                    language: "en".into(),
                    text: "Description".into(),
                },
            ],
            active_periods: vec![
                ActivePeriod {
                    start_time: Some(start),
                    end_time: Some(now + SignedDuration::from_hours(1)),
                },
                ActivePeriod {
                    start_time: Some(now - SignedDuration::from_hours(1)),
                    end_time: None,
                },
            ],
            entities: vec![
                AffectedEntity {
                    route_id: Some(route_id.clone()),
                    stop_id: Some(stop_id.clone()),
                    sort_order: 3,
                },
                AffectedEntity {
                    route_id: None,
                    stop_id: Some(stop_id.clone()),
                    sort_order: 0,
                },
                AffectedEntity {
                    route_id: Some(route_id.clone()),
                    stop_id: None,
                    sort_order: 1,
                },
            ],
        },
        data: MtaAlertData {
            display_before_active: 30,
            alert_type: "detour".into(),
            clone_id: None,
        },
    };
    owners
        .alerts
        .save_all(AlertCollection::MtaBus(vec![alert.clone()]))
        .await
        .unwrap();
    let retained = owners
        .alerts
        .get_all(Source::MtaBus, Some(now))
        .await
        .unwrap();
    assert_eq!(retained[0].translations.len(), 4);
    assert_eq!(retained[0].active_periods.len(), 2);
    assert_eq!(retained[0].entities.len(), 3);
    let (router, _) = backend::api::router(app_state_from_owners(owners.clone())).split_for_parts();
    let server = TestServer::new(router);
    let wire_id = alert.details.id.to_hex();
    let live = server.get("/alerts/mta_bus").await;
    live.assert_status_ok();
    assert_eq!(live.headers()[http::header::CACHE_CONTROL], "no-cache");
    let etag = live.headers()[http::header::ETAG]
        .to_str()
        .unwrap()
        .to_owned();
    server
        .get("/alerts/mta_bus")
        .add_header(http::header::IF_NONE_MATCH, etag.as_str())
        .await
        .assert_status(http::StatusCode::NOT_MODIFIED);

    for path in [
        "/alerts/mta_bus".to_owned(),
        format!("/alerts/mta_bus?at={}", now.as_second()),
    ] {
        let response = server.get(&path).await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["source"], "mta_bus");
        if path.contains("?at=") {
            assert_eq!(body["at"], json!(now.as_second()));
        } else {
            assert!(body.get("at").is_none());
        }
        let wire = &body["alerts"][0];
        assert_eq!(wire["id"], wire_id);
        assert_eq!(wire["alert_type"], "detour");
        assert!(wire.get("data").is_none());
        assert!(wire.get("original_id").is_none());
        assert!(wire.get("start_time").is_none());
        assert!(wire.get("created_at").is_none());
        assert_eq!(wire["updated_at"], json!(now.as_second()));
        assert!(wire.get("end_time").is_none());
        assert!(wire.get("recorded_at").is_none());
        assert!(wire.get("active_periods").is_none());
        assert!(wire.get("translations").is_none());
        assert_eq!(
            wire["header"],
            json!({"text": "HTML English", "html": true})
        );
        assert_eq!(wire["description"], json!({"text": "Description"}));
        assert_eq!(
            wire["entities"],
            json!([
                {"route_id": route_id, "sort_order": 1},
                {"route_id": route_id, "sort_order": 3, "stop_id": stop_id}
            ])
        );
    }
    alert.details.active_periods[1] = ActivePeriod {
        start_time: None,
        end_time: Some(now + SignedDuration::from_hours(3)),
    };
    owners
        .alerts
        .save_all(AlertCollection::MtaBus(vec![alert]))
        .await
        .unwrap();
    let ended: Value = server.get("/alerts/mta_bus").await.json();
    assert!(ended["alerts"][0].get("start_time").is_none());
    assert_eq!(
        ended["alerts"][0]["end_time"],
        json!((now + SignedDuration::from_hours(3)).as_second())
    );
}

#[tokio::test]
async fn feed_scoped_alerts_have_no_fabricated_provider_period() {
    let ctx = TestContext::new();
    let owners = ctx.owners();
    let observed = crate::support::fixed_time();
    owners
        .alerts
        .save_all(AlertCollection::NjtBus(vec![AlertDetails {
            id: AlertId::new(Source::NjtBus, "feed-scoped", None),
            original_id: "feed-scoped".into(),
            created_at: None,
            updated_at: observed,
            recorded_at: observed,
            translations: vec![AlertTranslation {
                section: AlertSection::Header,
                format: AlertFormat::Plain,
                language: "en".into(),
                text: "Feed-scoped notice".into(),
            }],
            active_periods: vec![],
            entities: vec![],
        }]))
        .await
        .unwrap();
    let server = TestServer::new(
        backend::api::router(app_state_from_owners(owners))
            .split_for_parts()
            .0,
    );
    let historical = server
        .get(&format!("/alerts/njt_bus?at={}", observed.as_second()))
        .await;
    historical.assert_status_ok();
    assert_eq!(
        historical.headers()[http::header::CACHE_CONTROL],
        "public, max-age=3600"
    );
    for path in [
        "/alerts/njt_bus".to_owned(),
        format!("/alerts/njt_bus?at={}", observed.as_second()),
    ] {
        let response = server.get(&path).await;
        response.assert_status_ok();
        let body: Value = response.json();
        assert_eq!(body["source"], "njt_bus");
        let alert = &body["alerts"][0];
        assert_eq!(
            alert["id"],
            AlertId::new(Source::NjtBus, "feed-scoped", None).to_hex()
        );
        assert!(alert.get("alert_type").is_none());
        assert_eq!(alert["header"], json!({"text": "Feed-scoped notice"}));
        assert!(alert.get("description").is_none());
        assert!(alert.get("original_id").is_none());
        assert!(alert.get("start_time").is_none());
        assert!(alert.get("end_time").is_none());
    }
}
