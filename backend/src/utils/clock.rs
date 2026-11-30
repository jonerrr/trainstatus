use chrono::{DateTime, Utc};

#[derive(Clone)]
pub enum Clock {
    System,
    #[cfg(feature = "fixture-capture")]
    Recorded(std::sync::Arc<std::sync::Mutex<DateTime<Utc>>>),
}

impl Clock {
    pub fn now(&self) -> DateTime<Utc> {
        match self {
            Self::System => Utc::now(),
            #[cfg(feature = "fixture-capture")]
            Self::Recorded(time) => *time.lock().unwrap(),
        }
    }
}
