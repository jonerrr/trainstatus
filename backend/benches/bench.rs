mod baseline;
mod workloads;

use anyhow::{Context, Result, bail, ensure};
use backend::source::Source;
use jiff::{SignedDuration, Timestamp};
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
}

fn parse_args(
    args: impl IntoIterator<Item = String>,
    options: &mut baseline::Options,
) -> Result<Invocation> {
    let mut workload: Option<String> = None;
    let mut child: Option<String> = None;
    let mut root: Option<PathBuf> = None;
    let mut source = "all".to_owned();
    let mut from: Option<Timestamp> = None;
    let mut minutes: i64 = 5;
    let mut warmup_minutes: i64 = 1;
    let mut trajectories = false;

    let mut custom = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        custom |= matches!(
            arg.as_str(),
            "--from" | "--source" | "--minutes" | "--warmup-minutes" | "--trajectories"
        );
        match arg.as_str() {
            "--save" | "--compare" => {
                let slot = if arg == "--save" {
                    &mut options.save
                } else {
                    &mut options.compare
                };
                ensure!(slot.is_none(), "duplicate {arg}");
                *slot = Some(iter.next().context("expected baseline name")?);
            }
            "--bench" => {
                // Cargo appends `--bench` when running `harness = false` targets.
            }
            "--trajectories" => {
                trajectories = true;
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

    let profile = match workload.as_deref() {
        Some("1h") => Some(("1h", 60)),
        Some("24h") => Some(("24h", 1440)),
        Some("72h") => Some(("72h", 4320)),
        _ => None,
    };
    if let Some((_, duration)) = profile {
        ensure!(
            !custom,
            "named profiles have fixed windows, sources and trajectory settings"
        );
        from = Some("2026-12-25T20:00:00Z".parse()?);
        minutes = duration;
        warmup_minutes = 15;
        root = root.or_else(|| std::env::var_os("TRAINSTATUS_BENCH_ROOT").map(PathBuf::from));
        ensure!(root.is_some(), "provide --root or TRAINSTATUS_BENCH_ROOT");
        workload = Some("recording".into());
    }
    if let Some(root) = root {
        ensure!(
            profile.is_some() || (options.save.is_none() && options.compare.is_none()),
            "use a named profile for --save or --compare"
        );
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
        let duration = SignedDuration::from_mins(minutes);
        let warmup = SignedDuration::from_mins(warmup_minutes);
        let root = root
            .canonicalize()
            .with_context(|| format!("missing or unreadable recording spool {}", root.display()))?;
        let is_history = mode == "history";
        return Ok(Invocation::Recording {
            args: workloads::recording::RecordingArgs {
                profile: profile.map(|(name, _)| name),
                workload: if is_history { "history" } else { "recording" },
                derive_trajectories: is_history || trajectories,
                root,
                sources,
                from,
                warmup,
                duration,
            },
        });
    }

    ensure!(!custom, "recording flags require --root");
    let selected = workload.unwrap_or_else(|| "all".to_owned());
    match selected.as_str() {
        "all" | "quick" | "ingestion" | "static_restart" | "retention" => {
            Ok(Invocation::Standard { workload: selected })
        }
        "recording" | "history" => bail!("the `{selected}` workload requires --root <spool>"),
        other => {
            bail!("unknown benchmark workload `{other}`; run with --help for available profiles")
        }
    }
}

fn print_help() {
    println!(
        "Backend benchmarks: committed-input and recorded-spool measurements.

Usage (from backend/):
  mise run bench [quick|all|ingestion|static_restart|retention] [--compare NAME] [--save NAME]
  mise run bench 1h|24h|72h [--root <spool>] [--compare NAME] [--save NAME]
  Named recordings default to TRAINSTATUS_BENCH_ROOT.
  mise run bench [recording|history] --root <spool> [--trajectories] [--source all|mta_subway|mta_bus|njt_bus] [--from <RFC3339>] [--minutes <n>] [--warmup-minutes <n>]

Each standard workload runs in its own process so peak RSS (VmHWM) is isolated.
Outputs one JSON object per line."
    );
}

fn run_child_process(workload: &str) -> Result<Value> {
    let exe = std::env::current_exe().context("resolve benchmark executable path")?;
    let output = Command::new(exe)
        .args(["--child", workload])
        .stderr(Stdio::inherit())
        .output()
        .with_context(|| format!("spawn benchmark child for `{workload}`"))?;
    ensure!(
        output.status.success(),
        "benchmark workload `{workload}` failed with status {}",
        output.status
    );
    Ok(serde_json::from_slice(&output.stdout)?)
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
    let mut options = baseline::Options::default();
    let invocation = parse_args(std::env::args().skip(1), &mut options)?;
    match invocation {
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
            let single = [workload.as_str()];
            let names = if matches!(workload.as_str(), "all" | "quick") {
                &STANDARD_WORKLOADS[..]
            } else {
                &single
            };
            for name in names {
                let run = options.prepare(name, None)?;
                let result = run_child_process(name)?;
                println!("{result}");
                if let Some(run) = run {
                    run.finish(result)?;
                }
            }
            Ok(())
        }
        Invocation::Recording { args } => {
            let run = options.prepare(args.profile.unwrap_or(args.workload), Some(&args))?;
            let result = workloads::recording::run(args).await?;
            println!("{result}");
            if let Some(run) = run {
                run.finish(result)?;
            }
            Ok(())
        }
    }
}
