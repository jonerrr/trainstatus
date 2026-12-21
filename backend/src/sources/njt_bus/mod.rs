pub mod alerts;
pub mod patterns;
pub mod realtime;
pub mod static_data;

use anyhow::Context;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::integrations::gtfs_realtime::FeedFuture;
use crate::integrations::{
    http,
    provider::{Input, Inputs},
};

const NJT_GTFS_AUTH_URL: &str = "https://pcsdata.njtransit.com/api/GTFSG2/authenticateUser";
pub const NJT_TRIP_UPDATES_URL: &str = "https://pcsdata.njtransit.com/api/GTFSG2/getTripUpdates";
pub const NJT_VEHICLE_POSITIONS_URL: &str =
    "https://pcsdata.njtransit.com/api/GTFSG2/getVehiclePositions";
pub const NJT_ALERTS_URL: &str = "https://pcsdata.njtransit.com/api/GTFSG2/getAlerts";

#[derive(serde::Deserialize)]
struct AuthResponse {
    #[serde(rename = "UserToken")]
    user_token: String,
}

/// Cached (token, acquired_at). Refreshed after 23 hours.
static NJT_GTFS_TOKEN: OnceLock<Mutex<Option<(String, Instant)>>> = OnceLock::new();

/// Only live requests need an NJT token. Refresh the cached token when it expires.
pub async fn token_for(inputs: Inputs<'_>) -> anyhow::Result<Option<String>> {
    if inputs.is_replay() {
        return Ok(None);
    }
    let mutex = NJT_GTFS_TOKEN.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().await;

    if let Some((ref token, acquired_at)) = *guard
        && acquired_at.elapsed() < Duration::from_secs(23 * 60 * 60)
    {
        return Ok(Some(token.clone()));
    }

    let token = authenticate()
        .await
        .context("NJT re-authentication failed")?;
    *guard = Some((token.clone(), Instant::now()));
    Ok(Some(token))
}

async fn authenticate() -> anyhow::Result<String> {
    let username = std::env::var("NJT_USERNAME").context("NJT_USERNAME env var not set")?;
    let password = std::env::var("NJT_PASSWORD").context("NJT_PASSWORD env var not set")?;

    let form = reqwest::multipart::Form::new()
        .text("username", username)
        .text("password", password);

    let resp: AuthResponse = crate::integrations::http::fetch(
        crate::integrations::http::realtime()
            .post(NJT_GTFS_AUTH_URL)
            .multipart(form),
        |response| async move { response.error_for_status()?.json().await },
    )
    .await?;

    Ok(resp.user_token)
}

/// Returns a [`FeedFuture`] that POSTs to an NJT GTFS-RT endpoint with a form token.
pub fn njt_post_future<'a>(
    inputs: Inputs<'a>,
    name: &'static str,
    url: &'static str,
    token: Option<String>,
) -> FeedFuture<'a> {
    Box::pin(download(inputs, name, http::realtime(), url, token))
}

pub async fn download(
    inputs: Inputs<'_>,
    name: &'static str,
    client: &reqwest::Client,
    url: &str,
    token: Option<String>,
) -> anyhow::Result<bytes::Bytes> {
    let input = Input::new(name);
    let result = inputs
        .bytes(input, || post(client, url, token.clone()))
        .await;
    if !inputs.is_replay()
        && let Err(error) = &result
        && let Some(status) = error
            .downcast_ref::<reqwest::Error>()
            .and_then(reqwest::Error::status)
        && matches!(status.as_u16(), 401 | 403)
    {
        // Another feed may have refreshed the shared token while this request was in flight.
        let mut cached = NJT_GTFS_TOKEN
            .get()
            .expect("authenticated request")
            .lock()
            .await;
        if cached.as_ref().map(|(value, _)| value) == token.as_ref() {
            *cached = None;
        }
        drop(cached);
        let fresh = token_for(inputs).await?;
        return inputs.bytes(input, || post(client, url, fresh)).await;
    }
    result
}

fn post(client: &reqwest::Client, url: &str, token: Option<String>) -> reqwest::RequestBuilder {
    let form = reqwest::multipart::Form::new()
        .text("token", token.expect("live NJT request requires a token"));
    client.post(url).multipart(form)
}

#[cfg(test)]
#[path = "tests/auth.rs"]
mod auth_tests;
