use std::sync::Mutex;

use anyhow::{Context, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::http;

#[cfg(test)]
#[path = "tests/provider.rs"]
mod tests;

/// Logical input names survive URL, authentication, and transport changes.
#[derive(Clone, Copy)]
pub struct Input<'a> {
    name: &'static str,
    key: Option<&'a str>,
}

impl<'a> Input<'a> {
    pub const fn new(name: &'static str) -> Self {
        Self { name, key: None }
    }

    pub const fn keyed(name: &'static str, key: &'a str) -> Self {
        Self {
            name,
            key: Some(key),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CapturedResponse {
    pub name: String,
    pub key: Option<String>,
    pub outcome: ResponseOutcome,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseOutcome {
    Body(#[serde(with = "serde_bytes")] Vec<u8>),
    Malformed(#[serde(with = "serde_bytes")] Vec<u8>),
    Http(u16),
    Timeout,
    Connect,
    BodyReadFailed,
    RequestFailed,
    Cancelled,
}

#[derive(Default)]
pub struct Capture(Mutex<Vec<CapturedResponse>>);

impl Capture {
    pub fn into_responses(self) -> Vec<CapturedResponse> {
        self.0.into_inner().unwrap()
    }

    fn start(&self, input: Input<'_>) -> usize {
        let mut responses = self.0.lock().unwrap();
        let index = responses.len();
        responses.push(CapturedResponse {
            name: input.name.to_owned(),
            key: input.key.map(str::to_owned),
            outcome: ResponseOutcome::Cancelled,
        });
        index
    }

    fn finish(&self, index: usize, result: &std::result::Result<Bytes, reqwest::Error>) {
        let outcome = match result {
            Ok(bytes) => ResponseOutcome::Body(bytes.to_vec()),
            Err(error) => match error.status() {
                Some(status) => ResponseOutcome::Http(status.as_u16()),
                None if error.is_timeout() => ResponseOutcome::Timeout,
                None if error.is_connect() => ResponseOutcome::Connect,
                None if error.is_body() => ResponseOutcome::BodyReadFailed,
                None => ResponseOutcome::RequestFailed,
            },
        };
        self.0.lock().unwrap()[index].outcome = outcome;
    }
}

/// Access to the provider inputs for one adapter call. Replay never builds requests.
#[derive(Clone, Copy)]
pub enum Inputs<'a> {
    Live,
    Record(&'a Capture),
    Replay(&'a [CapturedResponse]),
}

impl Inputs<'_> {
    pub fn is_replay(self) -> bool {
        matches!(self, Self::Replay(_))
    }

    pub async fn bytes(
        self,
        input: Input<'_>,
        request: impl FnOnce() -> reqwest::RequestBuilder,
    ) -> Result<Bytes> {
        if let Self::Replay(responses) = self {
            let captured = responses
                .iter()
                .find(|response| matches_input(response, input))
                .with_context(|| format!("capture is missing {} {:?}", input.name, input.key))?;
            return match &captured.outcome {
                ResponseOutcome::Body(bytes) | ResponseOutcome::Malformed(bytes) => {
                    Ok(Bytes::copy_from_slice(bytes))
                }
                ResponseOutcome::Http(status) => {
                    anyhow::bail!("recorded {} HTTP status {status}", input.name)
                }
                _ => anyhow::bail!("recorded {} request failed", input.name),
            };
        }
        let recording = match self {
            Self::Record(capture) => Some((capture, capture.start(input))),
            _ => None,
        };
        let result = http::fetch(request(), |response| async move {
            response.error_for_status()?.bytes().await
        })
        .await;
        if let Some((capture, index)) = recording {
            capture.finish(index, &result);
        }
        Ok(result?)
    }

    pub async fn json<T: DeserializeOwned>(
        self,
        input: Input<'_>,
        request: impl FnOnce() -> reqwest::RequestBuilder,
        check_status: bool,
    ) -> Result<T> {
        if matches!(self, Self::Live) {
            // Keep Reqwest's decode errors in the live HTTP metrics.
            return Ok(http::fetch(request(), |response| async move {
                let response = if check_status {
                    response.error_for_status()?
                } else {
                    response
                };
                response.json().await
            })
            .await?);
        }
        let bytes = self.bytes(input, request).await?;
        let decoded = serde_json::from_slice(&bytes);
        if decoded.is_err() {
            self.mark_malformed(input);
        }
        Ok(decoded?)
    }

    pub fn mark_malformed(self, input: Input<'_>) {
        if let Self::Record(capture) = self
            && let Some(response) = capture
                .0
                .lock()
                .unwrap()
                .iter_mut()
                .rev()
                .find(|response| matches_input(response, input))
            && let ResponseOutcome::Body(body) = &mut response.outcome
        {
            response.outcome = ResponseOutcome::Malformed(std::mem::take(body));
        }
    }
}

fn matches_input(response: &CapturedResponse, input: Input<'_>) -> bool {
    response.name == input.name && response.key.as_deref() == input.key
}
