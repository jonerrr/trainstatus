use crate::alerts::store::Alerts;
use crate::config::ProviderConfig;
use crate::network::index::NetworkIndex;
use crate::recording::{
    format::{FailureStage, StreamKind},
    runtime::CaptureRuntime,
};
use crate::source::Source;
use crate::telemetry::{Operation, operation, operation_error_type};
use crate::utils::clock::Clock;
use std::sync::Arc;
use tokio::{sync::watch, time::sleep};

pub async fn run(
    alerts: &Alerts,
    clock: &Clock,
    network_index: &NetworkIndex,
    capture: &CaptureRuntime,
    providers: Arc<ProviderConfig>,
    stop: watch::Receiver<bool>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut workers = Vec::new();
    for source in Source::ALL {
        let alerts = alerts.clone();
        let clock = clock.clone();
        let network_index = network_index.clone();
        let capture = capture.clone();
        let providers = providers.clone();
        let mut stop = stop.clone();

        workers.push(tokio::spawn(async move {
            loop {
                let attempt = async {
                    let _ = operation(source, Operation::AlertsPoll, async {
                        let static_rev = network_index.get(source).map(|r| r.revision_id);
                        let handle = capture.begin_attempt(source, StreamKind::Alerts, static_rev);
                        let collected = match crate::sources::collect_alerts(
                            source,
                            handle.inputs(&providers),
                            &clock,
                        )
                        .await
                        {
                            Ok(collected) => collected,
                            Err(error) => {
                                handle.finish_err(None);
                                tracing::error!(
                                    name: "trainstatus.alerts.failed",
                                    {
                                        error.message = %format_args!("{error:#}"),
                                        error.type = %operation_error_type(&error),
                                    },
                                    "alert pipeline failed"
                                );
                                return Err(error);
                            }
                        };
                        match collected {
                            Some(collection) => match alerts.save_all(collection).await {
                                Ok(count) => {
                                    handle.finish_success(count == 0);
                                    Ok(())
                                }
                                Err(error) => {
                                    handle.finish_err(Some(FailureStage::Persist));
                                    tracing::error!(
                                        name: "trainstatus.alerts.failed",
                                        {
                                            error.message = %format_args!("{error:#}"),
                                            error.type = %operation_error_type(&error),
                                        },
                                        "alert pipeline failed"
                                    );
                                    Err(error)
                                }
                            },
                            None => {
                                handle.finish_success(true);
                                Ok(())
                            }
                        }
                    })
                    .await;
                };
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop) => return,
                    _ = attempt => {}
                }
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|stop| *stop) => return,
                    _ = sleep(Source::ALERTS_INTERVAL) => {}
                }
            }
        }));
    }
    workers
}
