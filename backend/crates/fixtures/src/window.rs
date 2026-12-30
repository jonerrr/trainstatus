use std::{
    path::Path,
    sync::{Arc, Mutex},
};

use super::replay::{self, Options, Report};
use anyhow::{Context, Result, bail, ensure};
use backend::{
    app::LocalApplication,
    config::MapAssetsConfig,
    recording::{coverage::Coverage, spool},
    source::Source,
    storage::store::Storage,
    utils::clock::Clock,
};
use jiff::{SignedDuration, Timestamp};

pub struct Window {
    pub warmup_from: Timestamp,
    pub from: Timestamp,
    pub to: Timestamp,
}

impl Window {
    pub fn resolve(
        spool: &Path,
        sources: &[Source],
        start: Option<Timestamp>,
        warmup: SignedDuration,
        length: SignedDuration,
    ) -> Result<Self> {
        ensure!(!sources.is_empty(), "select at least one source");
        ensure!(
            warmup >= SignedDuration::ZERO && length > SignedDuration::ZERO,
            "warm-up must be nonnegative and length must be positive"
        );
        let pinned = start
            .map(|at| at.checked_sub(warmup).context("warm-up out of range"))
            .transpose()?;
        let total = warmup
            .checked_add(length)
            .context("window duration out of range")?;
        for (first, last) in shared_coverage(spool, sources)?.spans {
            let warmup_from = pinned.unwrap_or(first);
            if warmup_from < first || last.duration_since(warmup_from) < total {
                continue;
            }
            let from = warmup_from
                .checked_add(warmup)
                .context("warm-up out of range")?;
            let to = from
                .checked_add(length)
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
        LocalApplication::open(
            Storage::open(data_dir)?,
            clock,
            MapAssetsConfig::default(),
            None,
        )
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
