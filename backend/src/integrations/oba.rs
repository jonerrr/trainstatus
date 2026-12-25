use super::provider::{Input, Inputs};
use anyhow::bail;
use serde::{Deserialize, Serialize};
// TODO: combine other oba fetchers (like static mta bus data) into a common module

/// Generic OBA API fetch function that works with any OneBusAway-compatible API
pub async fn fetch_vehicles(
    inputs: Inputs<'_>,
    agency: &str,
    request: impl FnOnce(&crate::config::ProviderConfig) -> reqwest::RequestBuilder,
) -> anyhow::Result<Vec<VehicleStatus>> {
    let res: Response = inputs
        .json(Input::keyed("oba_vehicles", agency), request)
        .await?;

    if res.data.limit_exceeded {
        inputs.mark_malformed(Input::keyed("oba_vehicles", agency));
        bail!("OBA API limit exceeded");
    }
    if res.data.out_of_range {
        inputs.mark_malformed(Input::keyed("oba_vehicles", agency));
        bail!("OBA API request out of range");
    }

    Ok(res.data.list)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    // pub code: u16,
    // pub text: String,
    // #[serde(with = "jiff::fmt::serde::timestamp::millisecond::required")]
    // pub current_time: Timestamp,
    pub data: VehicleData,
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
    // last_location_update_time is always the same as last_update_time
    // #[serde(with = "jiff::fmt::serde::timestamp::millisecond::required")]
    // pub last_location_update_time: Timestamp,
    // #[serde(with = "jiff::fmt::serde::timestamp::millisecond::required")]
    // pub last_update_time: Timestamp,
    // pub location: Location,
    pub occupancy_capacity: Option<i32>,
    pub occupancy_count: Option<i32>,
    // pub occupancy_status: Option<i32>,
    pub phase: String,
    pub status: String,
    pub trip_id: Option<String>,
    pub vehicle_id: String,
}
