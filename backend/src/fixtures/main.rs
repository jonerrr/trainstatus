use std::{collections::BTreeMap, env, path::PathBuf, str::FromStr, time::Duration};

use anyhow::{Context, Result};
use backend::fixtures::{
    self, daily,
    recording::{self, spool},
    replay,
};
use backend::source::Source;

const DEFAULT_ROOT: &str = "tests/fixtures";

#[tokio::main]
async fn main() -> Result<()> {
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
        "record" => record(args).await,
        "inspect-recording" => inspect_recording(args),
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
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--paced" {
            options.paced = true;
            continue;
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

async fn record(args: Vec<String>) -> Result<()> {
    let mut source = None;
    let mut root = None;
    let mut duration = None;
    let mut max_gib: u64 = 64;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let value = args
            .next()
            .with_context(|| format!("{arg} requires a value"))?;
        match arg.as_str() {
            "--source" => source = Some(value),
            "--root" => root = Some(PathBuf::from(value)),
            "--duration-seconds" => {
                let seconds = value.parse().context("invalid --duration-seconds")?;
                anyhow::ensure!(seconds > 0, "--duration-seconds must be positive");
                duration = Some(Duration::from_secs(seconds));
            }
            "--max-spool-gib" => max_gib = value.parse().context("invalid --max-spool-gib")?,
            _ => anyhow::bail!("unrecognized record argument: {arg}"),
        }
    }
    let sources = expand_sources(source.as_deref().unwrap_or("all"))?;
    let root = root.context("--root is required for record")?;
    let max_bytes = max_gib
        .checked_mul(1024 * 1024 * 1024)
        .filter(|&bytes| bytes > 0)
        .context("--max-spool-gib must be a positive GiB count")?;
    if sources.contains(&Source::MtaBus) {
        require_env("MTA_OBA_API_KEY")?;
    }
    if sources.contains(&Source::NjtBus) {
        require_env("NJT_USERNAME")?;
        require_env("NJT_PASSWORD")?;
    }
    std::fs::create_dir_all(&root).with_context(|| format!("create {}", root.display()))?;
    let root = root.canonicalize()?;
    let data_root =
        PathBuf::from(env::var_os("TRAINSTATUS_DATA_DIR").unwrap_or_else(|| "data".into()));
    let data_root = match data_root.canonicalize() {
        Ok(path) => path,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            std::path::absolute(data_root)?
        }
        Err(error) => return Err(error).context("resolve TRAINSTATUS_DATA_DIR"),
    };
    anyhow::ensure!(
        !root.starts_with(data_root),
        "recording spool must be outside TRAINSTATUS_DATA_DIR"
    );
    let shutdown = tokio::signal::ctrl_c();
    #[cfg(unix)]
    let mut terminate = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let stop = async move {
        #[cfg(unix)]
        tokio::select! {
            result = shutdown => { result.expect("install Ctrl+C handler"); },
            _ = terminate.recv() => {},
        }
        #[cfg(not(unix))]
        shutdown.await.expect("install Ctrl+C handler");
    };
    eprintln!(
        "Recording {} into {}",
        sources
            .iter()
            .map(Source::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        root.display()
    );
    recording::record(
        recording::Options {
            root,
            sources,
            max_bytes,
            duration,
        },
        stop,
    )
    .await
}

fn require_env(name: &str) -> Result<()> {
    anyhow::ensure!(
        env::var(name).is_ok_and(|value| !value.is_empty()),
        "{name} must be set"
    );
    Ok(())
}

fn inspect_recording(args: Vec<String>) -> Result<()> {
    anyhow::ensure!(
        args.iter().any(|arg| arg == "--root"),
        "--root is required for inspect-recording"
    );
    let root = parse_root(args)?;
    anyhow::ensure!(
        root.join("v1").is_dir(),
        "{} is not a recording spool",
        root.display()
    );
    let mut summaries = BTreeMap::new();
    for source in Source::ALL {
        let summary = spool::inspect(&root, source)?;
        if summary.segments > 0 {
            summaries.insert(source.as_str(), summary);
        }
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
        "Backend fixtures: capture provider data and inspect committed test bundles.

Usage (from backend/):
  mise run fixtures record --root <dir> [--source <source>] [--duration-seconds <seconds>]
  mise run fixtures:inspect-recording --root <dir>
  mise run fixtures:publish --root <dir> --repository <host/path> --date <YYYY-MM-DD>
  mise run fixtures:fetch --root <new-dir> --reference <tag-or-digest> [--reference <tag-or-digest> ...]
  mise run fixtures:replay --root <dir> --data-dir <dir>
  mise run fixtures list [--root <dir>]
  mise run fixtures --help

Commands:
  record   Continuously capture raw provider polls into a local spool.
           --root is required. Defaults to --source all and --max-spool-gib 64.
           Use --duration-seconds for a bounded run. Ctrl+C or SIGTERM seals the spool.
  inspect-recording
           Verify sealed segments and referenced static inputs, then print coverage as JSON.
           --root is required.
  replay   Apply sealed polls to a new storage root using recorded UTC times.
           --root and --data-dir are required. Select --source all or one source.
           --from, --to, and --warmup-from take RFC3339 timestamps. Use --paced
           to reproduce the recorded delays between polls.
  export-day
           Stage a UTC day's sealed segments and referenced static inputs locally.
           Use --root <spool> --date <YYYY-MM-DD> --output <new-dir>.
  restore-days
           Merge and validate daily spools locally.
           Use --root <new-dir> --input <day-dir> [--input <day-dir> ...].
  list     Print every source/kind/scenario bundle found under the root.
List arguments:
  --root      Fixture root, default: tests/fixtures. --output is an alias.

Examples:
  mise run fixtures record --source all --root /var/tmp/trainstatus-capture --duration-seconds 900
  mise run fixtures:inspect-recording --root /var/tmp/trainstatus-capture
  mise run fixtures list"
    );
}
