use std::{
    borrow::Cow,
    fmt,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use super::http;
use crate::config::ProviderConfig;

#[cfg(test)]
#[path = "tests/provider.rs"]
mod tests;

mod serde_bytes_buf {
    use bytes::Bytes;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &Bytes, serializer: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(bytes.as_ref(), serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Bytes, D::Error> {
        let buf: serde_bytes::ByteBuf = serde_bytes::deserialize(deserializer)?;
        Ok(Bytes::from(buf.into_vec()))
    }
}

/// Typed HTTP status error returned when replaying a recorded non-2xx response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedHttpStatus {
    pub name: String,
    pub status: u16,
}

impl fmt::Display for RecordedHttpStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "recorded {} HTTP status {}", self.name, self.status)
    }
}

impl std::error::Error for RecordedHttpStatus {}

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

    pub const fn label(&self) -> &'static str {
        self.name
    }

    pub const fn keyed(name: &'static str, key: &'a str) -> Self {
        Self {
            name,
            key: Some(key),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CapturedResponse {
    pub name: String,
    pub key: Option<String>,
    pub outcome: ResponseOutcome,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResponseOutcome {
    Body(#[serde(with = "serde_bytes_buf")] Bytes),
    Malformed(#[serde(with = "serde_bytes_buf")] Bytes),
    Http(u16),
    Timeout,
    Connect,
    BodyReadFailed,
    RequestFailed,
    Cancelled,
}

pub struct CaptureBudget {
    used: AtomicU64,
    limit: u64,
}

impl CaptureBudget {
    pub fn new(limit: u64) -> Self {
        Self {
            used: AtomicU64::new(0),
            limit,
        }
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }
}

#[derive(Default)]
pub struct CapturedResponses {
    pub responses: Vec<CapturedResponse>,
    budget: Option<Arc<CaptureBudget>>,
    bytes: u64,
}

impl CapturedResponses {
    fn reserve(&mut self, bytes: u64) -> bool {
        if let Some(budget) = &self.budget
            && budget
                .used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(bytes)
                        .filter(|total| *total <= budget.limit)
                })
                .is_err()
        {
            return false;
        }
        self.bytes += bytes;
        true
    }

    pub fn bytes(&self) -> u64 {
        self.bytes
    }
}

impl Drop for CapturedResponses {
    fn drop(&mut self) {
        if let Some(budget) = &self.budget {
            budget.used.fetch_sub(self.bytes, Ordering::Relaxed);
        }
    }
}

pub struct Capture(Mutex<Result<CapturedResponses, u64>>);

impl Default for Capture {
    fn default() -> Self {
        Self(Mutex::new(Ok(CapturedResponses::default())))
    }
}

impl Capture {
    pub fn bounded(budget: Arc<CaptureBudget>) -> Self {
        Self(Mutex::new(Ok(CapturedResponses {
            budget: Some(budget),
            responses: Vec::new(),
            bytes: 0,
        })))
    }

    pub fn finish(self) -> Result<CapturedResponses, u64> {
        self.0.into_inner().unwrap()
    }

    pub fn failure_hint(&self) -> Option<(bool, String)> {
        let state = self.0.lock().unwrap();
        let responses = &state.as_ref().ok()?.responses;
        let mut seen = std::collections::HashSet::new();
        let mut fetch_failure = None;
        for response in responses.iter().rev() {
            if !seen.insert((&response.name, &response.key)) {
                continue;
            }
            match response.outcome {
                ResponseOutcome::Malformed(_) => return Some((true, response.name.clone())),
                ResponseOutcome::Body(_) | ResponseOutcome::Cancelled => {}
                _ => {
                    fetch_failure.get_or_insert(&response.name);
                }
            }
        }
        fetch_failure.map(|name| (false, name.clone()))
    }

    fn start(&self, input: Input<'_>) -> Option<usize> {
        let mut state = self.0.lock().unwrap();
        let captured = state.as_mut().ok()?;
        let bytes = (input.name.len() + input.key.map_or(0, str::len) + 64) as u64;
        if !captured.reserve(bytes) {
            *state = Err(captured.bytes.saturating_add(bytes));
            return None;
        }
        let index = captured.responses.len();
        captured.responses.push(CapturedResponse {
            name: input.name.to_owned(),
            key: input.key.map(str::to_owned),
            outcome: ResponseOutcome::Cancelled,
        });
        Some(index)
    }

    fn finish_body(&self, index: usize, body: &Bytes) {
        let mut state = self.0.lock().unwrap();
        if let Ok(captured) = state.as_mut() {
            let bytes = body.len() as u64;
            if captured.reserve(bytes) {
                captured.responses[index].outcome = ResponseOutcome::Body(body.clone());
            } else {
                *state = Err(captured.bytes.saturating_add(bytes));
            }
        }
    }

    #[cfg(test)]
    pub fn record_body(&self, input: Input<'_>, body: &Bytes) {
        let index = self.start(input).expect("reserve capture slot");
        self.finish_body(index, body);
    }

    #[cfg(test)]
    pub fn record_body_if_fits(&self, input: Input<'_>, body: &Bytes) {
        if let Some(index) = self.start(input) {
            self.finish_body(index, body);
        }
    }

    fn finish_error(&self, index: usize, error: &reqwest::Error) {
        let outcome = match error.status() {
            Some(status) => ResponseOutcome::Http(status.as_u16()),
            None if error.is_timeout() => ResponseOutcome::Timeout,
            None if error.is_connect() => ResponseOutcome::Connect,
            None if error.is_body() => ResponseOutcome::BodyReadFailed,
            None => ResponseOutcome::RequestFailed,
        };
        if let Ok(captured) = self.0.lock().unwrap().as_mut() {
            captured.responses[index].outcome = outcome;
        }
    }
}

enum FetchError {
    Transport(reqwest::Error),
    Decode(serde_json::Error),
}

impl From<reqwest::Error> for FetchError {
    fn from(error: reqwest::Error) -> Self {
        Self::Transport(error)
    }
}

/// Access to the provider inputs for one adapter call. Replay never builds requests.
#[derive(Clone, Copy)]
pub enum Inputs<'a> {
    Live(&'a ProviderConfig),
    Record(&'a ProviderConfig, &'a Capture),
    Replay(&'a [CapturedResponse]),
}

pub fn replay_bytes(responses: &[CapturedResponse], input: Input<'_>) -> Result<Bytes> {
    // An authentication retry retains both attempts in capture order.
    let captured = responses
        .iter()
        .rfind(|response| matches_input(response, input))
        .with_context(|| format!("capture is missing {} {:?}", input.name, input.key))?;
    match &captured.outcome {
        ResponseOutcome::Body(bytes) | ResponseOutcome::Malformed(bytes) => Ok(bytes.clone()),
        ResponseOutcome::Http(status) => Err(anyhow::Error::new(RecordedHttpStatus {
            name: input.name.to_owned(),
            status: *status,
        })),
        _ => anyhow::bail!("recorded {} request failed", input.name),
    }
}

impl<'a> Inputs<'a> {
    pub async fn bytes(
        self,
        input: Input<'_>,
        request: impl FnOnce(&'a ProviderConfig) -> reqwest::RequestBuilder,
    ) -> Result<Bytes> {
        let (providers, recording) = match self {
            Self::Live(providers) => (providers, None),
            Self::Record(providers, capture) => (
                providers,
                capture.start(input).map(|index| (capture, index)),
            ),
            Self::Replay(responses) => return replay_bytes(responses, input),
        };
        let result = http::fetch(request(providers), |response| async move {
            response.error_for_status()?.bytes().await
        })
        .await;
        if let Some((capture, index)) = recording {
            match &result {
                Ok(bytes) => capture.finish_body(index, bytes),
                Err(error) => capture.finish_error(index, error),
            }
        }
        Ok(result?)
    }

    pub async fn json<T: DeserializeOwned>(
        self,
        input: Input<'_>,
        request: impl FnOnce(&'a ProviderConfig) -> reqwest::RequestBuilder,
    ) -> Result<T> {
        let (providers, recording) = match self {
            Self::Live(providers) => (providers, None),
            Self::Record(providers, capture) => (
                providers,
                capture.start(input).map(|index| (capture, index)),
            ),
            Self::Replay(responses) => {
                return Ok(serde_json::from_slice(&replay_bytes(responses, input)?)?);
            }
        };
        let result = http::fetch_with(
            request(providers),
            |response| async move {
                let bytes = response
                    .error_for_status()
                    .map_err(reqwest::Error::without_url)?
                    .bytes()
                    .await
                    .map_err(reqwest::Error::without_url)?;
                if let Some((capture, index)) = recording {
                    capture.finish_body(index, &bytes);
                }
                serde_json::from_slice(&bytes).map_err(|error| {
                    self.mark_malformed(input);
                    FetchError::Decode(error)
                })
            },
            |error| match error {
                FetchError::Transport(error) => http::error_type(error),
                FetchError::Decode(_) => Cow::Borrowed("decode"),
            },
        )
        .await;
        match result {
            Ok(value) => Ok(value),
            Err(FetchError::Transport(error)) => {
                if let Some((capture, index)) = recording {
                    capture.finish_error(index, &error);
                }
                Err(error.into())
            }
            Err(FetchError::Decode(error)) => Err(error.into()),
        }
    }

    pub fn mark_malformed(self, input: Input<'_>) {
        if let Self::Record(_, capture) = self
            && let Ok(captured) = capture.0.lock().unwrap().as_mut()
            && let Some(response) = captured
                .responses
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
