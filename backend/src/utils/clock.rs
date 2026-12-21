use chrono::{DateTime, Utc};

#[derive(Clone)]
pub enum Clock {
    System,
    Recorded(std::sync::Arc<std::sync::Mutex<DateTime<Utc>>>),
}

impl Clock {
    pub fn now(&self) -> DateTime<Utc> {
        match self {
            Self::System => Utc::now(),
            Self::Recorded(time) => *time.lock().unwrap(),
        }
    }
}
