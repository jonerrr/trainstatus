use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use super::replay::{self, Options, Report};
use crate::{
    app::LocalApplication,
    recording::{coverage::Coverage, spool},
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};
use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};

pub struct Window {
    pub warmup_from: DateTime<Utc>,
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
}

impl Window {
    pub fn resolve(
        spool: &Path,
        sources: &[Source],
        start: Option<DateTime<Utc>>,
        warmup: TimeDelta,
        length: TimeDelta,
    ) -> Result<Self> {
        ensure!(!sources.is_empty(), "select at least one source");
        ensure!(
            warmup >= TimeDelta::zero() && length > TimeDelta::zero(),
            "warm-up must be nonnegative and length must be positive"
        );
        let pinned = start
            .map(|at| {
                at.checked_sub_signed(warmup)
                    .context("warm-up out of range")
            })
            .transpose()?;
        let total = warmup
            .checked_add(&length)
            .context("window duration out of range")?;
        for (first, last) in shared_coverage(spool, sources)?.spans {
            let warmup_from = pinned.unwrap_or(first);
            if warmup_from < first || last - warmup_from < total {
                continue;
            }
            let from = warmup_from
                .checked_add_signed(warmup)
                .context("warm-up out of range")?;
            let to = from
                .checked_add_signed(length)
                .context("window end out of range")?;
            if to <= last {
                return Ok(Self {
                    warmup_from,
                    from,
                    to,
                });
            }
        }
        bail!(
            "no shared sealed recording covers the requested window including warm-up for {sources:?}"
        )
    }

    pub async fn replay(
        &self,
        spool: &Path,
        data_dir: &Path,
        sources: &[Source],
    ) -> Result<Report> {
        let options = Options {
            root: spool.to_owned(),
            data_dir: data_dir.to_owned(),
            sources: sources.to_vec(),
            from: Some(self.from),
            to: Some(self.to),
            warmup_from: Some(self.warmup_from),
            paced: false,
            record_timings: true,
            retry_failures: false,
            speed: 1.0,
            serve_addr: None,
            derive_trajectories: false,
        };
        replay::replay(options).await
    }

    pub fn reopen(&self, data_dir: &Path) -> Result<LocalApplication> {
        let clock = Clock::Recorded(Arc::new(Mutex::new(self.to)));
        LocalApplication::open(Storage::open(data_dir)?, clock)
    }
}

fn shared_coverage(root: &Path, sources: &[Source]) -> Result<Coverage> {
    let mut common: Option<Coverage> = None;
    for &source in sources {
        let mut coverage = Coverage::default();
        for segment in spool::scan_segments(root, source)? {
            coverage.extend(segment.index.coverage);
        }
        if let Some(common) = &mut common {
            common.intersect(&coverage);
        } else {
            common = Some(coverage);
        }
    }
    Ok(common.unwrap_or_default())
}
