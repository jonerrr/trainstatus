pub mod alerts;
pub mod patterns;
pub mod realtime;
pub mod static_data;

use anyhow::Context;
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::sync::Mutex;

use crate::config::ProviderConfig;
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
async fn token_for(providers: &ProviderConfig) -> anyhow::Result<String> {
    let mutex = NJT_GTFS_TOKEN.get_or_init(|| Mutex::new(None));
    let mut guard = mutex.lock().await;

    if let Some((ref token, acquired_at)) = *guard
        && acquired_at.elapsed() < Duration::from_secs(23 * 60 * 60)
    {
        return Ok(token.clone());
    }

    let token = authenticate(providers)
        .await
        .context("NJT re-authentication failed")?;
    *guard = Some((token.clone(), Instant::now()));
    Ok(token)
}

async fn authenticate(providers: &ProviderConfig) -> anyhow::Result<String> {
    let form = reqwest::multipart::Form::new()
        .text("username", providers.njt_username.clone())
        .text("password", providers.njt_password.clone());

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
) -> FeedFuture<'a> {
    Box::pin(download(inputs, name, http::realtime(), url))
}

pub async fn download(
    inputs: Inputs<'_>,
    name: &'static str,
    client: &reqwest::Client,
    url: &str,
) -> anyhow::Result<bytes::Bytes> {
    let input = Input::new(name);
    let providers = match inputs {
        Inputs::Replay(responses) => {
            return crate::integrations::provider::replay_bytes(responses, input);
        }
        Inputs::Live(providers) | Inputs::Record(providers, _) => providers,
    };
    let token = token_for(providers).await?;
    let result = inputs
        .bytes(input, |_| post(client, url, token.clone()))
        .await;
    if let Err(error) = &result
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
        if cached.as_ref().map(|(value, _)| value) == Some(&token) {
            *cached = None;
        }
        drop(cached);
        let fresh = token_for(providers).await?;
        return inputs.bytes(input, |_| post(client, url, fresh)).await;
    }
    result
}

fn post(client: &reqwest::Client, url: &str, token: String) -> reqwest::RequestBuilder {
    let form = reqwest::multipart::Form::new().text("token", token);
    client.post(url).multipart(form)
}

#[cfg(test)]
#[path = "tests/auth.rs"]
mod auth_tests;
