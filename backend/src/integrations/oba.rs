use super::provider::{Input, Inputs};
use anyhow::bail;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

#[derive(Debug, Deserialize)]
pub struct ObaResponse<T> {
    pub code: u16,
    pub data: T,
}

/// Fetch and unwrap a OneBusAway JSON envelope, verifying `code == 200`.
pub async fn fetch_json<T: DeserializeOwned>(
    inputs: Inputs<'_>,
    input: Input<'_>,
    request: impl FnOnce(&crate::config::ProviderConfig) -> reqwest::RequestBuilder,
) -> anyhow::Result<T> {
    let response: ObaResponse<T> = inputs.json(input, request).await?;
    if response.code != 200 {
        inputs.mark_malformed(input);
        bail!("OBA {} returned code {}", input.label(), response.code);
    }
    Ok(response.data)
}

/// Generic OBA API fetch function that works with any OneBusAway-compatible API
pub async fn fetch_vehicles(
    inputs: Inputs<'_>,
    agency: &str,
    request: impl FnOnce(&crate::config::ProviderConfig) -> reqwest::RequestBuilder,
) -> anyhow::Result<Vec<VehicleStatus>> {
    let input = Input::keyed("oba_vehicles", agency);
    let data: VehicleData = fetch_json(inputs, input, request).await?;

    if data.limit_exceeded {
        inputs.mark_malformed(input);
        bail!("OBA API limit exceeded");
    }
    if data.out_of_range {
        inputs.mark_malformed(input);
        bail!("OBA API request out of range");
    }

    Ok(data.list)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VehicleData {
    pub limit_exceeded: bool,
    pub out_of_range: bool,
    pub list: Vec<VehicleStatus>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VehicleStatus {
    pub occupancy_capacity: Option<i32>,
    pub occupancy_count: Option<i32>,
    pub phase: String,
    pub status: String,
    pub trip_id: Option<String>,
    pub vehicle_id: String,
}
