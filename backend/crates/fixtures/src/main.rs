use std::{collections::BTreeMap, env, path::PathBuf, str::FromStr};

use anyhow::{Context, Result};
use backend::recording::{coverage::Coverage, format::SPOOL_VERSION_DIR, spool};
use backend::source::Source;
use fixtures::{self, audit, daily, failures, replay};

#[cfg(not(target_env = "msvc"))]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const DEFAULT_ROOT: &str = "tests/fixtures";

#[tokio::main]
async fn main() -> Result<()> {
    init_logging()?;
    let mut args = env::args().skip(1).collect::<Vec<_>>();
    let Some(command) = args.first().cloned() else {
        print_usage();
        anyhow::bail!("missing command");
    };
    args.remove(0);
    if matches!(command.as_str(), "--help" | "-h" | "help")
        || args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--help" | "-h"))
    {
        print_usage();
        return Ok(());
    }

    match command.as_str() {
        "inspect-recording" => inspect_recording(args),
        "audit-trajectories" => audit_trajectories(args).await,
        "failures" => list_failures(args),
        "extract" => extract_event(args),
        "replay" => replay_recording(args).await,
        "export-day" => export_day(args),
        "restore-days" => restore_days(args),
        "list" => list(args),
        _ => {
            print_usage();
            anyhow::bail!("unknown command: {command}");
        }
    }
}

fn init_logging() -> Result<()> {
    let Ok(filter) = env::var("RUST_LOG") else {
        return Ok(());
    };
    if filter.trim().is_empty() {
        return Ok(());
    }
    let env_filter =
        tracing_subscriber::EnvFilter::try_new(filter).context("invalid RUST_LOG filter")?;
    let _ = tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(env_filter)
        .try_init();
    Ok(())
}

fn list_failures(args: Vec<String>) -> Result<()> {
    let mut root = None;
    let mut sources = Source::ALL.to_vec();
    let mut from = None;
    let mut to = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--source" => sources = expand_sources(&value)?,
            "--from" => from = Some(value.parse().context("invalid --from timestamp")?),
            "--to" => to = Some(value.parse().context("invalid --to timestamp")?),
            _ => anyhow::bail!("unrecognized failures argument: {arg}"),
        }
    }
    let root = root.context("--root is required for failures")?;
    let entries = failures::list_failures(&root, &sources, from, to)?;
    println!("{}", serde_json::to_string_pretty(&entries)?);
    Ok(())
}

fn extract_event(args: Vec<String>) -> Result<()> {
    let mut root = None;
    let mut event = None;
    let mut output = None;
    let mut warmup_from = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--event" => event = Some(value.parse().context("invalid --event UUID")?),
            "--output" => output = Some(PathBuf::from(value)),
            "--warmup-from" => {
                warmup_from = Some(value.parse().context("invalid --warmup-from timestamp")?)
            }
            _ => anyhow::bail!("unrecognized extract argument: {arg}"),
        }
    }
    let case = failures::extract_event(
        &root.context("--root is required for extract")?,
        event.context("--event is required for extract")?,
        &output.context("--output is required for extract")?,
        warmup_from,
    )?;
    println!("{}", serde_json::to_string_pretty(&case)?);
    Ok(())
}

fn export_day(args: Vec<String>) -> Result<()> {
    let mut root = None;
    let mut date = None;
    let mut output = None;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--date" => date = Some(value.parse().context("expected --date YYYY-MM-DD")?),
            "--output" => output = Some(PathBuf::from(value)),
            _ => anyhow::bail!("unrecognized export-day argument: {arg}"),
        }
    }
    daily::export_day(
        &root.context("--root is required for export-day")?,
        date.context("--date is required for export-day")?,
        &output.context("--output is required for export-day")?,
    )
}

fn restore_days(args: Vec<String>) -> Result<()> {
    let mut root = None;
    let mut inputs = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--input" => inputs.push(PathBuf::from(value)),
            _ => anyhow::bail!("unrecognized restore-days argument: {arg}"),
        }
    }
    daily::restore_days(
        &inputs,
        &root.context("--root is required for restore-days")?,
    )
}

async fn replay_recording(args: Vec<String>) -> Result<()> {
    let mut options = replay::Options {
        root: PathBuf::new(),
        data_dir: PathBuf::new(),
        sources: Source::ALL.to_vec(),
        from: None,
        to: None,
        warmup_from: None,
        paced: false,
        record_timings: false,
        retry_failures: false,
        speed: 1.0,
        serve_addr: None,
        derive_trajectories: false,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--paced" => {
                options.paced = true;
                continue;
            }
            "--retry-failures" => {
                options.retry_failures = true;
                continue;
            }
            _ => {}
        }
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => options.root = value.into(),
            "--data-dir" => options.data_dir = value.into(),
            "--source" => options.sources = expand_sources(&value)?,
            "--from" => options.from = Some(value.parse().context("invalid --from timestamp")?),
            "--to" => options.to = Some(value.parse().context("invalid --to timestamp")?),
            "--warmup-from" => {
                options.warmup_from =
                    Some(value.parse().context("invalid --warmup-from timestamp")?)
            }
            "--speed" => {
                options.speed = value.parse().context("invalid --speed value")?;
            }
            "--serve" => {
                options.serve_addr = Some(value);
                options.derive_trajectories = true;
            }
            _ => anyhow::bail!("unrecognized replay argument: {arg}"),
        }
    }
    anyhow::ensure!(
        !options.root.as_os_str().is_empty(),
        "--root is required for replay"
    );
    anyhow::ensure!(
        !options.data_dir.as_os_str().is_empty(),
        "--data-dir is required for replay"
    );
    println!(
        "{}",
        serde_json::to_string_pretty(&replay::replay(options).await?)?
    );
    Ok(())
}

async fn audit_trajectories(args: Vec<String>) -> Result<()> {
    let mut root = None;
    let mut sources = Source::ALL.to_vec();
    let mut from = None;
    let mut minutes: i64 = 60;
    let mut warmup_minutes: i64 = 10;
    let mut historical_samples: usize = 12;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--root" => root = Some(PathBuf::from(value)),
            "--source" => sources = expand_sources(&value)?,
            "--from" => from = Some(value.parse().context("invalid --from timestamp")?),
            "--minutes" => {
                minutes = value
                    .parse()
                    .context("expected integer minutes for --minutes")?;
                anyhow::ensure!(minutes > 0, "--minutes must be positive");
            }
            "--warmup-minutes" => {
                warmup_minutes = value
                    .parse()
                    .context("expected integer minutes for --warmup-minutes")?;
                anyhow::ensure!(warmup_minutes >= 0, "--warmup-minutes must be nonnegative");
            }
            "--historical-samples" => {
                historical_samples = value
                    .parse()
                    .context("expected nonnegative integer for --historical-samples")?;
            }
            _ => anyhow::bail!("unrecognized audit-trajectories argument: {arg}"),
        }
    }
    let options = audit::Options {
        root: root.context("--root is required for audit-trajectories")?,
        sources,
        from,
        warmup: jiff::SignedDuration::from_mins(warmup_minutes),
        duration: jiff::SignedDuration::from_mins(minutes),
        historical_samples,
    };
    println!(
        "{}",
        serde_json::to_string_pretty(&audit::run(options).await?)?
    );
    Ok(())
}

fn inspect_recording(args: Vec<String>) -> Result<()> {
    anyhow::ensure!(
        args.iter().any(|arg| arg == "--root"),
        "--root is required for inspect-recording"
    );
    let mut args = args;
    let reindex = args.iter().any(|arg| arg == "--reindex");
    args.retain(|arg| arg != "--reindex");
    let root = parse_root(args)?;
    anyhow::ensure!(
        root.join(SPOOL_VERSION_DIR).is_dir(),
        "{} is not a {SPOOL_VERSION_DIR} recording spool",
        root.display()
    );
    let mut summaries = BTreeMap::new();
    let mut shared: Option<Coverage> = None;
    for source in Source::ALL {
        let summary = spool::inspect(&root, source, reindex)?;
        if summary.segments > 0 {
            let mut value = serde_json::to_value(&summary)?;
            value["coverage"] = summary.coverage.report();
            summaries.insert(source.as_str(), value);
            if let Some(common) = &mut shared {
                common.intersect(&summary.coverage);
            } else {
                shared = Some(summary.coverage);
            }
        }
    }
    if let Some(shared) = shared {
        summaries.insert("shared_coverage", shared.report());
    }
    println!("{}", serde_json::to_string_pretty(&summaries)?);
    Ok(())
}

fn list(args: Vec<String>) -> Result<()> {
    let root = parse_root(args)?;
    for (path, manifest) in fixtures::discover_manifests(&root)? {
        println!(
            "{}/{}/{} ({})",
            manifest.source,
            manifest.kind,
            manifest.scenario,
            path.display()
        );
    }
    Ok(())
}

fn parse_root(args: Vec<String>) -> Result<PathBuf> {
    let mut root = PathBuf::from(DEFAULT_ROOT);
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--root" | "--output" => {
                root = PathBuf::from(args.next().context("--root requires a value")?)
            }
            other => anyhow::bail!("unrecognized argument: {other}"),
        }
    }
    Ok(root)
}

fn expand_sources(value: &str) -> Result<Vec<Source>> {
    if value == "all" {
        Ok(Source::ALL.to_vec())
    } else {
        Ok(vec![Source::from_str(value)?])
    }
}

fn print_usage() {
    println!(
        "Backend fixtures: inspect, extract, retry and replay v3 capture spools.

Usage (from backend/):
  mise run fixtures:inspect-recording --root <dir> [--reindex]
  mise run fixtures:audit-trajectories --root <dir> [--source <all|source>] [--from <RFC3339>] [--minutes <n>] [--warmup-minutes <n>] [--historical-samples <n>]
  mise run fixtures failures --root <dir> [--source <all|source>] [--from <RFC3339>] [--to <RFC3339>]
  mise run fixtures extract --root <dir> --event <uuid> --output <new-dir> [--warmup-from <RFC3339>]
  mise run fixtures:publish --root <dir> --repository <host/path> --date <YYYY-MM-DD>
  mise run fixtures:fetch --root <new-dir> --reference <tag-or-digest> [--reference <tag-or-digest> ...]
  mise run fixtures:replay --root <dir> --data-dir <new-dir> [--retry-failures] [--paced [--speed <f64>]] [--serve <addr>]
  mise run fixtures list [--root <dir>]
  mise run fixtures --help

Commands:
  inspect-recording
           Verify sealed v3 segments and referenced blobs, then print coverage as JSON.
           --root is required.
  audit-trajectories
           Replay a sealed recording with live trajectory derivation and report coverage,
           continuity, physics, GPS agreement, and live-vs-historical parity as JSON.
  failures List failed, degraded, and cancelled attempts with durable event IDs, stage,
           repeat count, available inputs, and missing dependencies.
  extract  Export a single failure event by durable UUID into a minimal self-contained
           v3 spool with case.json (no secrets/URLs/headers), referenced static and
           payload blobs, and optional warmup events (--warmup-from <RFC3339>).
           Replay extracted cases directly with `fixtures replay --root <dir> --retry-failures`.
  replay   Apply sealed polls to a new storage root using recorded UTC times.
           --root and --data-dir are required. Select --source all or one source.
           --from, --to, and --warmup-from take RFC3339 timestamps. Use --retry-failures
           to retry captured failures against current decoders (failed static candidates
           run in an isolated scratch store). Use --paced [--speed <f64>] to scale delays
           between polls, and --serve <addr> to serve the local HTTP API with trajectories.
  export-day
           Stage a UTC day's sealed segments and referenced blobs locally.
           Use --root <spool> --date <YYYY-MM-DD> --output <new-dir>.
  restore-days
           Merge and validate daily spools locally.
           Use --root <new-dir> --input <day-dir> [--input <day-dir> ...].
  list     Print every source/kind/scenario bundle found under the root.
List arguments:
  --root      Fixture root, default: tests/fixtures. --output is an alias.

Examples:
  mise run fixtures:inspect-recording --root /var/tmp/trainstatus-capture
  mise run fixtures failures --root /var/tmp/trainstatus-capture --source mta_subway
  mise run fixtures:replay --root /var/tmp/trainstatus-capture --data-dir /var/tmp/replay-1 --retry-failures
  mise run fixtures list"
    );
}
