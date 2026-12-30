use super::{memory_kib, process_write_bytes, storage_breakdown};
use anyhow::Result;
use fixtures::window::Window;
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{Layer, layer::Context, prelude::*};

#[derive(Default)]
struct Maintenance {
    at: i64,
    retire_us: u64,
    checkpoint_us: u64,
}

impl Visit for Maintenance {
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
    fn record_i64(&mut self, f: &Field, v: i64) {
        if f.name() == "at" {
            self.at = v;
        }
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        match f.name() {
            "retire_us" => self.retire_us = v,
            "checkpoint_us" => self.checkpoint_us = v,
            _ => {}
        }
    }
}

#[derive(Clone, Default)]
struct Events(Arc<Mutex<Vec<Maintenance>>>);

impl<S: Subscriber> Layer<S> for Events {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut sample = Maintenance::default();
        event.record(&mut sample);
        self.0.lock().unwrap().push(sample);
    }
}

pub struct Measurements {
    events: Events,
    stop: mpsc::Sender<()>,
    growth: thread::JoinHandle<Result<Vec<Value>>>,
}

impl Measurements {
    pub fn start(data: &Path) -> Result<Self> {
        let events = Events::default();
        tracing_subscriber::registry()
            .with(
                events
                    .clone()
                    .with_filter(tracing_subscriber::filter::filter_fn(|m| {
                        m.target() == "trainstatus::maintenance"
                    })),
            )
            .try_init()?;
        let data = data.to_owned();
        let (stop, rx) = mpsc::channel();
        let growth = thread::spawn(move || {
            let start = Instant::now();
            let mut samples = vec![];
            while let Err(mpsc::RecvTimeoutError::Timeout) =
                rx.recv_timeout(Duration::from_secs(15))
            {
                // Files can disappear as owners reclaim blocks.
                if let Ok(files) = storage_breakdown(&data) {
                    samples.push(json!({
                        "elapsed_seconds": start.elapsed().as_secs(),
                        "rss_kib": memory_kib("VmRSS:"),
                        "store_bytes": files.values().sum::<u64>(),
                        "write_bytes": process_write_bytes()?,
                    }));
                }
            }
            Ok(samples)
        });
        Ok(Self {
            events,
            stop,
            growth,
        })
    }

    pub fn finish(self, window: &Window) -> Result<Value> {
        drop(self.stop);
        let growth = self.growth.join().expect("growth sampler panicked")?;
        let mut samples = self.events.0.lock().unwrap();
        samples.retain(|s| (window.from.as_second()..window.to.as_second()).contains(&s.at));
        let stats = |metric: fn(&Maintenance) -> u64| {
            let mut ms: Vec<_> = samples.iter().map(|s| metric(s) as f64 / 1000.).collect();
            if ms.is_empty() {
                return Value::Null;
            }
            ms.sort_by(f64::total_cmp);
            let p = |n: usize| ms[(ms.len() * n).div_ceil(100) - 1];
            json!({
                "p50": p(50), "p95": p(95), "p99": p(99),
                "max": ms.last(), "total": ms.iter().sum::<f64>(),
            })
        };
        Ok(json!({
            "growth": growth,
            "maintenance_count": samples.len(),
            "retire_ms": stats(|s| s.retire_us),
            "checkpoint_ms": stats(|s| s.checkpoint_us),
            "maintenance_ms": stats(|s| s.retire_us + s.checkpoint_us),
        }))
    }
}
