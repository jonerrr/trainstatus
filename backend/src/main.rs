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
    let application = backend::app::build(config).await?;

    let app = backend::app::http_service(application.state.clone(), &api_prefix);

    let listener = tokio::net::TcpListener::bind(&address).await?;
    tracing::info!(name: "trainstatus.listening", address = %listener.local_addr()?, "Listening");

    let shutdown_app = std::sync::Arc::new(tokio::sync::Mutex::new(Some(application)));
    let app_for_shutdown = shutdown_app.clone();
    axum::serve(listener, ServiceExt::<Request>::into_make_service(app))
        .with_graceful_shutdown(async move {
            shutdown_signal().await;
            tracing::info!(name: "trainstatus.stopping", "Stopping Train Status API");
            if let Some(app) = app_for_shutdown.lock().await.take() {
                app.shutdown().await;
            }
        })
        .await?;
    if let Some(app) = shutdown_app.lock().await.take() {
        app.shutdown().await;
    }
    Ok(())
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
