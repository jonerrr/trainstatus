use axum::{ServiceExt, extract::Request};
use backend::VERSION;
use std::process::ExitCode;
use tokio::signal;

// Use jemalloc instead of the system allocator to curb RSS growth from glibc
// malloc arena retention/fragmentation under our threaded, bursty workload.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[tokio::main]
async fn main() -> ExitCode {
    let telemetry = backend::telemetry::init().await;
    let result = run().await;
    let exit = match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            tracing::error!(
                name: "trainstatus.failed",
                { error.message = %format_args!("{error:#}") },
                "Backend failed"
            );
            ExitCode::FAILURE
        }
    };
    telemetry.shutdown().await;
    exit
}

async fn run() -> anyhow::Result<()> {
    tracing::info!(name: "trainstatus.started", version = VERSION, "Starting Train Status API");
    let config = backend::config::AppConfig::from_env()?;
    let address = config.server.address.clone();
    let api_prefix = config.server.api_prefix.clone();
    let listener = tokio::net::TcpListener::bind(&address).await?;
    let application = backend::app::build(config).await?;

    let app = backend::app::http_service(application.state.clone(), &api_prefix);
    let readiness = application.state.readiness.clone();
    tracing::info!(name: "trainstatus.listening", address = %listener.local_addr()?, "Listening");

    let (drain, drained) = tokio::sync::oneshot::channel::<()>();
    let server = std::future::IntoFuture::into_future(
        axum::serve(listener, ServiceExt::<Request>::into_make_service(app))
            .with_graceful_shutdown(async move {
                let _ = drained.await;
            }),
    );
    tokio::pin!(server);
    let result = tokio::select! {
        served = &mut server => {
            served?;
            application.shutdown().await;
            return Ok(());
        }
        _ = shutdown_signal() => Ok(()),
        error = application.fatal_error() => {
            tracing::error!(
                name: "trainstatus.fatal",
                { error.message = %format_args!("{error:#}") },
                "Unrecoverable failure; exiting so the process can be restarted"
            );
            Err(error)
        }
    };
    tracing::info!(name: "trainstatus.stopping", "Stopping Train Status API");
    readiness.mark_shutting_down();
    let _ = drain.send(());
    const NORMAL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
    const FATAL_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);
    let drain_timeout = if result.is_err() {
        FATAL_DRAIN_TIMEOUT
    } else {
        NORMAL_DRAIN_TIMEOUT
    };
    match tokio::time::timeout(drain_timeout, server).await {
        Ok(served) if result.is_ok() => served?,
        Ok(_) => {}
        Err(_) => {
            tracing::warn!(
                name: "trainstatus.drain_timeout",
                "HTTP server drain timed out; continuing shutdown"
            );
        }
    }
    application.shutdown().await;
    result
}

async fn shutdown_signal() {
    let ctrl_c = async {
        signal::ctrl_c()
            .await
            .expect("failed to install Ctrl+C handler");
    };

    #[cfg(unix)]
    let terminate = async {
        signal::unix::signal(signal::unix::SignalKind::terminate())
            .expect("failed to install signal handler")
            .recv()
            .await;
    };

    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
}
