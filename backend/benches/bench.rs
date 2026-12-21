mod workloads;

use anyhow::{Context, Result, bail, ensure};
use backend::source::Source;
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;
use std::path::PathBuf;
use std::process::{Command, Stdio};

// Match the backend executable's allocator for RSS measurements.
#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const STANDARD_WORKLOADS: [&str; 3] = ["ingestion", "static_restart", "retention"];

enum Invocation {
    Help,
    Child {
        workload: String,
    },
    Standard {
        workload: String,
    },
    Recording {
        args: workloads::recording::RecordingArgs,
    },
    History {
        args: workloads::history::HistoryArgs,
    },
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Invocation> {
    let mut workload: Option<String> = None;
    let mut child: Option<String> = None;
    let mut root: Option<PathBuf> = None;
    let mut source = "all".to_owned();
    let mut from: Option<DateTime<Utc>> = None;
    let mut minutes: i64 = 5;
    let mut warmup_minutes: i64 = 1;

    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--bench" => {
                // Cargo appends `--bench` when running `harness = false` targets.
            }
            "--help" | "-h" => return Ok(Invocation::Help),
            "--child" => {
                ensure!(child.is_none(), "duplicate --child flag");
                child = Some(iter.next().context("--child requires a workload name")?);
            }
            "--root" => {
                ensure!(root.is_none(), "duplicate --root flag");
                root = Some(PathBuf::from(
                    iter.next().context("--root requires a spool directory")?,
                ));
            }
            "--source" => {
                source = iter.next().context("--source requires a value")?;
            }
            "--from" => {
                let raw = iter
                    .next()
                    .context("--from requires an RFC 3339 timestamp")?;
                from =
                    Some(raw.parse().with_context(|| {
                        format!("expected an RFC 3339 --from timestamp: {raw}")
                    })?);
            }
            "--minutes" => {
                let raw = iter
                    .next()
                    .context("--minutes requires a positive integer")?;
                minutes = raw
                    .parse()
                    .with_context(|| format!("expected integer minutes for --minutes: {raw}"))?;
                ensure!(minutes > 0, "--minutes must be positive");
            }
            "--warmup-minutes" => {
                let raw = iter
                    .next()
                    .context("--warmup-minutes requires a nonnegative integer")?;
                warmup_minutes = raw.parse().with_context(|| {
                    format!("expected integer minutes for --warmup-minutes: {raw}")
                })?;
                ensure!(warmup_minutes >= 0, "--warmup-minutes must be nonnegative");
            }
            other if other.starts_with('-') => {
                bail!("unrecognized benchmark flag: {other}");
            }
            other => {
                ensure!(
                    workload.is_none(),
                    "unexpected extra workload argument: {other}"
                );
                workload = Some(other.to_owned());
            }
        }
    }

    if let Some(name) = child {
        ensure!(
            root.is_none() && workload.is_none(),
            "--child cannot be combined with --root or positional workload"
        );
        return Ok(Invocation::Child { workload: name });
    }

    if let Some(root) = root {
        let mode = workload.as_deref().unwrap_or("recording");
        ensure!(
            matches!(mode, "recording" | "history"),
            "only `recording` and `history` accept --root (got `{mode}`)"
        );
        let sources = match source.as_str() {
            "all" => Source::ALL.to_vec(),
            other => vec![
                other
                    .parse()
                    .with_context(|| format!("unknown --source value: {other}"))?,
            ],
        };
        let duration = TimeDelta::try_minutes(minutes).context("--minutes out of range")?;
        let warmup =
            TimeDelta::try_minutes(warmup_minutes).context("--warmup-minutes out of range")?;
        let root = root
            .canonicalize()
            .with_context(|| format!("missing or unreadable recording spool {}", root.display()))?;
        return if mode == "history" {
            Ok(Invocation::History {
                args: workloads::history::HistoryArgs {
                    root,
                    sources,
                    from,
                    warmup,
                    duration,
                },
            })
        } else {
            Ok(Invocation::Recording {
                args: workloads::recording::RecordingArgs {
                    root,
                    sources,
                    from,
                    warmup,
                    duration,
                },
            })
        };
    }

    let selected = workload.unwrap_or_else(|| "all".to_owned());
    match selected.as_str() {
        "all" | "ingestion" | "static_restart" | "retention" => {
            Ok(Invocation::Standard { workload: selected })
        }
        "recording" | "history" => bail!("the `{selected}` workload requires --root <spool>"),
        other => bail!(
            "unknown benchmark workload `{other}` (expected: all, ingestion, static_restart, retention, recording --root <spool>, or history --root <spool>)"
        ),
    }
}

fn print_help() {
    println!(
        "Backend benchmarks: committed-input and recorded-spool measurements.

Usage (from backend/):
  mise run bench [all|ingestion|static_restart|retention]
  mise run bench [recording|history] --root <spool> [--source all|mta_subway|mta_bus|njt_bus] [--from <RFC3339>] [--minutes <n>] [--warmup-minutes <n>]

Each standard workload runs in its own process so peak RSS (VmHWM) is isolated.
Outputs one JSON object per line."
    );
}

fn run_child_process(workload: &str) -> Result<()> {
    let exe = std::env::current_exe().context("resolve benchmark executable path")?;
    let status = Command::new(exe)
        .args(["--child", workload])
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .status()
        .with_context(|| format!("spawn benchmark child for `{workload}`"))?;
    ensure!(
        status.success(),
        "benchmark workload `{workload}` failed with status {status}"
    );
    Ok(())
}

async fn run_standard(name: &str) -> Result<Value> {
    match name {
        "ingestion" => workloads::ingestion::run().await,
        "static_restart" => workloads::static_restart::run().await,
        "retention" => workloads::retention::run().await,
        other => bail!("unknown standard benchmark workload `{other}`"),
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    match parse_args(std::env::args().skip(1))? {
        Invocation::Help => {
            print_help();
            Ok(())
        }
        Invocation::Child { workload } => {
            let result = run_standard(&workload).await?;
            println!("{result}");
            Ok(())
        }
        Invocation::Standard { workload } => {
            if workload == "all" {
                for name in STANDARD_WORKLOADS {
                    run_child_process(name)?;
                }
            } else {
                let result = run_standard(&workload).await?;
                println!("{result}");
            }
            Ok(())
        }
        Invocation::Recording { args } => {
            let result = workloads::recording::run(args).await?;
            println!("{result}");
            Ok(())
        }
        Invocation::History { args } => {
            let result = workloads::history::run(args).await?;
            println!("{result}");
            Ok(())
        }
    }
}
