use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use std::{fmt, str::FromStr, time::Duration};
use utoipa::ToSchema;

#[derive(Copy, Clone, Hash, Eq, PartialEq, Debug, Serialize, Deserialize, ToSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    MtaSubway,
    MtaBus,
    NjtBus,
    // below not implemented yet
    // Lirr,
    // Mnr,
    // NjtRail,
}

impl Source {
    /// Stable slot in source registries, matching `ALL`.
    pub const fn index(self) -> usize {
        match self {
            Self::MtaSubway => 0,
            Self::MtaBus => 1,
            Self::NjtBus => 2,
        }
    }

    pub const ALL: [Self; 3] = [Self::MtaSubway, Self::MtaBus, Self::NjtBus];
    pub const REALTIME_INTERVAL: Duration = Duration::from_secs(30);
    pub const ALERTS_INTERVAL: Duration = Duration::from_secs(60);

    pub fn timezone(self) -> TimeZone {
        let name = match self {
            Self::MtaSubway | Self::MtaBus | Self::NjtBus => "America/New_York",
        };
        TimeZone::get(name).expect("bundled IANA timezone")
    }

    pub const fn static_refresh_interval(self) -> Duration {
        let days = match self {
            Self::MtaSubway | Self::MtaBus => 3,
            Self::NjtBus => 1,
        };
        Duration::from_secs(days * 24 * 60 * 60)
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Source::MtaSubway => "mta_subway",
            Source::MtaBus => "mta_bus",
            Source::NjtBus => "njt_bus",
            // Source::Lirr => "lirr",
            // Source::Mnr => "mnr",
            // Source::NjtRail => "njt_rail",
        }
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Source {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "mta_subway" => Ok(Self::MtaSubway),
            "mta_bus" => Ok(Self::MtaBus),
            "njt_bus" => Ok(Self::NjtBus),
            other => anyhow::bail!("unknown source: {other}"),
        }
    }
}
