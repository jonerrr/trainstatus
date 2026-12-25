use super::*;

fn empty_feed() -> FeedFuture<'static> {
    Box::pin(async {
        let feed = FeedMessage {
            header: crate::feed::FeedHeader {
                gtfs_realtime_version: "2.0".into(),
                ..Default::default()
            },
            entity: vec![],
        };
        Ok(feed.encode_to_vec().into())
    })
}

#[tokio::test]
async fn complete_empty_feeds_are_successful_snapshots() {
    let feeds = fetch_feeds(
        Inputs::Replay(&[]),
        vec![("trips", empty_feed()), ("positions", empty_feed())],
    )
    .await
    .unwrap();
    assert_eq!(feeds.len(), 2);
    assert!(feeds.iter().all(|feed| feed.entity.is_empty()));
}

#[tokio::test]
async fn a_failed_required_feed_rejects_the_partial_collection() {
    for failed_label in ["trips", "positions"] {
        let failed: FeedFuture = Box::pin(async { anyhow::bail!("provider unavailable") });
        let feeds = vec![(failed_label, failed), ("other", empty_feed())];
        let error = fetch_feeds(Inputs::Replay(&[]), feeds).await.unwrap_err();
        assert!(error.to_string().contains(failed_label));
        assert!(format!("{error:#}").contains("provider unavailable"));
    }
}

#[tokio::test]
async fn an_undecodable_required_feed_rejects_the_collection() {
    let invalid: FeedFuture = Box::pin(async { Ok(vec![0xff].into()) });
    let error = fetch_feeds(
        Inputs::Replay(&[]),
        vec![("trips", empty_feed()), ("positions", invalid)],
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains("decode feed positions"));
}

#[test]
fn stop_events_preserve_absolute_time_fallbacks() {
    let event = |time| crate::feed::trip_update::StopTimeEvent {
        time,
        ..Default::default()
    };
    for (arrival, departure, expected) in [
        (Some(event(Some(10))), Some(event(Some(20))), Some((10, 20))),
        (Some(event(Some(10))), None, Some((10, 10))),
        (None, Some(event(Some(20))), Some((20, 20))),
        (Some(event(None)), Some(event(Some(20))), None),
        (Some(event(Some(10))), Some(event(None)), None),
        (None, None, None),
        (Some(event(Some(i64::MAX))), None, None),
    ] {
        assert_eq!(
            stop_event_times(arrival, departure).map(|(a, d)| (a.as_second(), d.as_second())),
            expected
        );
    }
}
