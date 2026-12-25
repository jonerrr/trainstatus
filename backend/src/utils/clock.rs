use std::sync::{Arc, Mutex};

use jiff::Timestamp;

#[derive(Clone)]
pub enum Clock {
    System,
    Recorded(Arc<Mutex<Timestamp>>),
}

impl Clock {
    pub fn now(&self) -> Timestamp {
        match self {
            Self::System => Timestamp::now(),
            Self::Recorded(time) => *time.lock().unwrap(),
        }
    }
}

pub fn trunc_micros(ts: Timestamp) -> Timestamp {
    Timestamp::new(ts.as_second(), (ts.subsec_nanosecond() / 1_000) * 1_000)
        .expect("truncated timestamp stays in range")
}

pub fn trunc_secs(ts: Timestamp) -> Timestamp {
    Timestamp::from_second(ts.as_second()).expect("truncated timestamp stays in range")
}
