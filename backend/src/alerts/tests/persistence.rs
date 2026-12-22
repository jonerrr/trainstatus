use super::support::{TestDir, install_bus_route, manifest_generation};
use crate::alerts::store::Alerts;
use crate::alerts::types::{
    ActivePeriod, AffectedEntity, AlertCollection, AlertDetails, AlertFormat, AlertSection,
    AlertTranslation, MtaAlert, MtaAlertData, resolve_alert_id,
};
use crate::network::index::NetworkIndex;
use crate::operations::identity::AlertId;
use crate::source::Source;
use crate::utils::clock::Clock;
use chrono::{DateTime, Utc};

fn open_alerts(dir: &TestDir) -> Alerts {
    Alerts::new(dir.storage(), NetworkIndex::new(), Clock::System).expect("open alerts")
}

async fn seed(store: &Alerts) -> AlertDetails {
    let now = Utc::now();
    let created_at = now - chrono::Duration::hours(1);
    let mut alert = AlertDetails {
        id: resolve_alert_id(Source::NjtBus, "cache-test", created_at),
        original_id: "cache-test".into(),
        created_at,
        updated_at: now,
        recorded_at: now,
        translations: Vec::new(),
        active_periods: Vec::new(),
        entities: Vec::new(),
    };
    alert.translations.push(AlertTranslation {
        section: AlertSection::Header,
        format: AlertFormat::Plain,
        language: "en".into(),
        text: "Original".into(),
    });
    alert.active_periods.push(ActivePeriod {
        start_time: alert.created_at,
        end_time: None,
    });
    store
        .save_all(AlertCollection::NjtBus(vec![alert.clone()]))
        .await
        .unwrap();
    store
        .get_all(Source::NjtBus, None)
        .await
        .unwrap()
        .into_iter()
        .find(|a| a.original_id == alert.original_id)
        .expect("seeded alert")
        .details
        .clone()
}

#[tokio::test]
async fn historical_and_current_reads_follow_accepted_content_replacement() {
    let dir = TestDir::new();
    let store = open_alerts(&dir);
    let mut alert = seed(&store).await;
    let _ = store.get_all(Source::NjtBus, None).await.unwrap();
    alert.translations[0].text = "Accepted update".into();
    store
        .save_all(AlertCollection::NjtBus(vec![alert.clone()]))
        .await
        .unwrap();
    let current = store.get_all(Source::NjtBus, None).await.unwrap();
    let historical = store
        .get_all(Source::NjtBus, Some(alert.recorded_at))
        .await
        .unwrap();
    assert_eq!(current[0].translations[0].text, "Accepted update");
    assert_eq!(historical[0].translations[0].text, "Accepted update");
}

#[tokio::test]
async fn replacement_removes_children_and_empty_poll_clears_live_but_keeps_declared_history() {
    let dir = TestDir::new();
    let owner = open_alerts(&dir);
    let mut alert = seed(&owner).await;
    let mut obsolete = alert.translations[0].clone();
    obsolete.language = "es".into();
    let future_period = ActivePeriod {
        start_time: alert.created_at + chrono::Duration::days(3),
        end_time: None,
    };
    let original = alert.clone();
    alert.translations.push(obsolete);
    alert.active_periods.push(future_period);
    owner
        .save_all(AlertCollection::NjtBus(vec![alert]))
        .await
        .unwrap();
    owner
        .save_all(AlertCollection::NjtBus(vec![original.clone()]))
        .await
        .unwrap();
    let current = owner.get_all(Source::NjtBus, None).await.unwrap();
    assert_eq!(current[0].translations.len(), 1);
    assert_eq!(current[0].active_periods.len(), 1);
    owner
        .save_all(AlertCollection::NjtBus(vec![]))
        .await
        .unwrap();
    assert!(
        owner
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .is_empty()
    );
    let historical = owner
        .get_all(
            Source::NjtBus,
            Some(original.recorded_at + chrono::Duration::days(2)),
        )
        .await
        .unwrap();
    assert_eq!(historical[0].id, original.id);
}

fn empty_period_alert(
    original_id: &str,
    created_at: DateTime<Utc>,
    recorded_at: DateTime<Utc>,
    text: &str,
) -> AlertDetails {
    AlertDetails {
        id: resolve_alert_id(Source::NjtBus, original_id, created_at),
        original_id: original_id.into(),
        created_at,
        updated_at: recorded_at,
        recorded_at,
        translations: vec![AlertTranslation {
            section: AlertSection::Header,
            format: AlertFormat::Plain,
            language: "en".into(),
            text: text.into(),
        }],
        active_periods: Vec::new(),
        entities: Vec::new(),
    }
}

#[tokio::test]
async fn inferred_presence_reappearance_opens_new_window() {
    let dir = TestDir::new();
    let store = open_alerts(&dir);
    let first_seen = DateTime::parse_from_rfc3339("2025-02-03T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let created_at = first_seen - chrono::Duration::hours(1);
    let alert = empty_period_alert("presence", created_at, first_seen, "Round one");
    store
        .save_all(AlertCollection::NjtBus(vec![alert.clone()]))
        .await
        .unwrap();
    store
        .save_all(AlertCollection::NjtBus(vec![]))
        .await
        .unwrap();
    let gap = Utc::now();
    assert!(
        store
            .get_all(Source::NjtBus, Some(gap))
            .await
            .unwrap()
            .is_empty()
    );
    let second_seen = Utc::now();
    let mut again = alert;
    again.recorded_at = second_seen;
    again.updated_at = second_seen;
    again.translations[0].text = "Round two".into();
    store
        .save_all(AlertCollection::NjtBus(vec![again]))
        .await
        .unwrap();
    drop(store);
    let store = open_alerts(&dir);
    assert_eq!(
        store
            .get_all(Source::NjtBus, Some(second_seen))
            .await
            .unwrap()[0]
            .translations[0]
            .text,
        "Round two"
    );
    assert!(
        store
            .get_all(Source::NjtBus, Some(gap))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        store
            .get_all(Source::NjtBus, Some(first_seen))
            .await
            .unwrap()[0]
            .translations[0]
            .text,
        "Round two"
    );
}

#[tokio::test]
async fn inferred_presence_survives_store_restart() {
    let dir = TestDir::new();
    let storage = dir.storage();
    let recorded_at = DateTime::parse_from_rfc3339("2025-02-03T12:00:00Z")
        .unwrap()
        .with_timezone(&Utc);
    let created_at = recorded_at - chrono::Duration::hours(1);
    {
        let store = Alerts::new(storage.clone(), NetworkIndex::new(), Clock::System).unwrap();
        let alert = empty_period_alert("presence", created_at, recorded_at, "Restart");
        store
            .save_all(AlertCollection::NjtBus(vec![alert]))
            .await
            .unwrap();
    }
    let reopened = Alerts::new(storage, NetworkIndex::new(), Clock::System).unwrap();
    assert_eq!(
        reopened
            .get_all(Source::NjtBus, Some(recorded_at))
            .await
            .unwrap()
            .len(),
        1
    );
    assert!(
        reopened
            .get_all(
                Source::NjtBus,
                Some(recorded_at - chrono::Duration::minutes(5))
            )
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn typed_writes_inherit_source_and_keep_other_sources_current() {
    let dir = TestDir::new();
    let index = NetworkIndex::new();
    let route_id = "TEST_ROUTE";
    install_bus_route(&index, route_id);
    let alerts = Alerts::new(dir.storage(), index, Clock::System).unwrap();
    let njt = seed(&alerts).await;
    let mut bus = MtaAlert {
        details: AlertDetails {
            id: AlertId::new(Source::MtaBus, "bus-seed", njt.created_at),
            original_id: njt.original_id.clone(),
            created_at: njt.created_at,
            updated_at: njt.updated_at,
            recorded_at: njt.recorded_at,
            translations: njt.translations.clone(),
            active_periods: njt.active_periods.clone(),
            entities: vec![AffectedEntity {
                route_id: Some(route_id.into()),
                stop_id: None,
                sort_order: 2,
            }],
        },
        data: MtaAlertData {
            display_before_active: 0,
            alert_type: "detour".into(),
            clone_id: None,
        },
    };
    alerts
        .save_all(AlertCollection::MtaBus(vec![bus.clone()]))
        .await
        .unwrap();
    let stable_id = resolve_alert_id(
        Source::MtaBus,
        &bus.details.original_id,
        bus.details.created_at,
    );
    bus.details.id = AlertId::new(Source::MtaBus, "stale-upsert-id", bus.details.created_at);
    bus.details.translations[0].text = "Bus replacement".into();
    alerts
        .save_all(AlertCollection::MtaBus(vec![bus.clone()]))
        .await
        .unwrap();
    let stored = alerts
        .get_all(Source::MtaBus, Some(bus.details.recorded_at))
        .await
        .unwrap();
    assert_eq!(stored[0].id, stable_id);
    assert_eq!(stored[0].translations[0].text, "Bus replacement");
    bus.details.id = AlertId::new(Source::MtaBus, "stale-clone-id", bus.details.created_at);
    bus.data.clone_id = Some(njt.original_id.clone());
    bus.details.original_id = "cloned-bus-alert".into();
    alerts
        .save_all(AlertCollection::MtaBus(vec![bus]))
        .await
        .unwrap();
    assert_eq!(
        alerts.get_all(Source::MtaBus, None).await.unwrap()[0].original_id,
        "cloned-bus-alert"
    );
    alerts
        .save_all(AlertCollection::MtaBus(vec![]))
        .await
        .unwrap();
    assert!(
        alerts
            .get_all(Source::MtaBus, None)
            .await
            .unwrap()
            .is_empty()
    );
    let untouched = alerts.get_all(Source::NjtBus, None).await.unwrap();
    assert_eq!(untouched[0].id, njt.id);
    assert_eq!(untouched[0].translations[0].text, "Original");
}

#[tokio::test]
async fn identical_poll_skips_publication_generation() {
    let dir = TestDir::new();
    let store = open_alerts(&dir);
    let alert = seed(&store).await;
    let before = manifest_generation(&dir);
    store
        .save_all(AlertCollection::NjtBus(vec![alert]))
        .await
        .unwrap();
    let after = manifest_generation(&dir);
    assert_eq!(before, after);
}

#[tokio::test]
async fn restart_retains_live_and_historical_alerts() {
    let dir = TestDir::new();
    let storage = dir.storage();
    let alert = {
        let store = Alerts::new(storage.clone(), NetworkIndex::new(), Clock::System).unwrap();
        let alert = seed(&store).await;
        store
            .save_all(AlertCollection::NjtBus(vec![]))
            .await
            .unwrap();
        alert
    };
    let reopened = Alerts::new(storage, NetworkIndex::new(), Clock::System).unwrap();
    assert!(
        reopened
            .get_all(Source::NjtBus, None)
            .await
            .unwrap()
            .is_empty()
    );
    let historical = reopened
        .get_all(Source::NjtBus, Some(alert.recorded_at))
        .await
        .unwrap();
    assert_eq!(historical[0].id, alert.id);
}
