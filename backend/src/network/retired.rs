use crate::geometry::Geom;
use crate::network::types::stop::StopData;
use crate::source::Source;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetiredRoute {
    pub color: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RetiredStop {
    pub data: StopData,
    pub geom: Geom,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetiredNetworkIndex {
    pub routes: HashMap<Source, HashMap<String, RetiredRoute>>,
    pub stops: HashMap<Source, HashMap<String, RetiredStop>>,
}
