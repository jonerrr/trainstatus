use crate::workloads::{fixture_root, recording::RecordingArgs};
use anyhow::{Context, Result, ensure};
use backend::recording::spool::sealed_segments_in_range;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    path::{Path, PathBuf},
    process::Command,
};

#[derive(Default)]
pub struct Options {
    pub save: Option<String>,
    pub compare: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct Snapshot {
    version: u32,
    profile: String,
    input: Value,
    environment: Value,
    result: Value,
}

pub struct Run {
    current: Snapshot,
    previous: Option<Snapshot>,
    destination: Option<PathBuf>,
}

fn path(name: &str, profile: &str) -> Result<PathBuf> {
    ensure!(
        !name.is_empty()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')),
        "invalid baseline name: {name}"
    );
    Ok(Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("benches/baselines")
        .join(name)
        .join(format!("{profile}.json")))
}

fn hash_file(hash: &mut blake3::Hasher, path: &Path) -> Result<()> {
    let mut file = File::open(path)?;
    hash.update(&file.metadata()?.len().to_le_bytes());
    std::io::copy(&mut file, hash)?;
    Ok(())
}

fn hash_directory(hash: &mut blake3::Hasher, path: &Path) -> Result<()> {
    let mut entries = fs::read_dir(path)?.collect::<std::io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        hash.update(entry.file_name().as_encoded_bytes());
        if entry.file_type()?.is_dir() {
            hash_directory(hash, &entry.path())?;
        } else {
            hash_file(hash, &entry.path())?;
        }
    }
    Ok(())
}

fn input(profile: &str, args: Option<&RecordingArgs>) -> Result<Value> {
    let mut hash = blake3::Hasher::new();
    if let Some(args) = args {
        let from = args.from.context("expected fixed start")?;
        let warmup = from - args.warmup;
        let to = from + args.duration;
        for &source in &args.sources {
            hash.update(source.as_str().as_bytes());
            let segments = sealed_segments_in_range(&args.root, source, Some(warmup), Some(to))?;
            for segment in segments {
                hash_file(&mut hash, &segment.path)?;
            }
        }
        if profile == "72h" {
            hash.update(include_bytes!("workloads/probes.jsonl"));
        }
        return Ok(json!({
            "segments_and_probes_blake3": hash.finalize().to_string(),
            "from": from,
            "warmup_from": warmup,
            "to": to,
            "trajectories": args.derive_trajectories,
        }));
    }
    let fixtures = fixture_root();
    if profile != "static_restart" {
        hash_directory(&mut hash, &fixtures.join("mta_bus/static/basic"))?;
        hash_directory(&mut hash, &fixtures.join("mta_bus/realtime/basic"))?;
    }
    if profile != "ingestion" {
        hash_directory(&mut hash, &fixtures.join("njt_bus/static/basic/raw"))?;
    }
    Ok(json!({"fixtures_blake3":hash.finalize().to_string()}))
}

fn environment() -> Result<Value> {
    let command = |program: &str, args: &[&str]| -> Result<String> {
        let output = Command::new(program).args(args).output()?;
        ensure!(output.status.success(), "{program} {args:?} failed");
        Ok(String::from_utf8(output.stdout)?.trim().to_owned())
    };
    let cpu = fs::read_to_string("/proc/cpuinfo")?;
    Ok(json!({
        "commit":command("git",&["rev-parse","HEAD"])?,
        "dirty":!command("git",&["status","--porcelain","--",".",":!benches/baselines"])?.is_empty(),
        "rustc":command("rustc",&["-V"])?,
        "platform":command("uname",&["-smr"])?,
        "cpu":cpu.lines().find_map(|line|line.strip_prefix("model name")?.split_once(':').map(|(_,v)|v.trim())),
        "threads":std::thread::available_parallelism()?.get(),
    }))
}

impl Options {
    pub fn prepare(&self, profile: &str, args: Option<&RecordingArgs>) -> Result<Option<Run>> {
        if self.save.is_none() && self.compare.is_none() {
            return Ok(None);
        }
        let destination = self.save.as_deref().map(|n| path(n, profile)).transpose()?;
        if let Some(p) = &destination {
            ensure!(!p.try_exists()?, "refusing to overwrite {}", p.display());
        }
        let previous = if let Some(name) = &self.compare {
            let p = path(name, profile)?;
            let snapshot: Snapshot = serde_json::from_reader(
                File::open(&p).with_context(|| format!("open {}", p.display()))?,
            )?;
            ensure!(
                snapshot.version == 1 && snapshot.profile == profile,
                "incompatible baseline: {}",
                p.display()
            );
            Some(snapshot)
        } else {
            None
        };
        let current = Snapshot {
            version: 1,
            profile: profile.into(),
            input: input(profile, args)?,
            environment: environment()?,
            result: Value::Null,
        };
        if let Some(old) = &previous {
            ensure!(
                old.input == current.input,
                "{profile}: inputs differ; refusing comparison\nold: {}\nnew: {}",
                old.input,
                current.input
            );
            for field in ["cpu", "threads", "rustc", "platform"] {
                if old.environment[field] != current.environment[field] {
                    eprintln!(
                        "environment: {field}: {} -> {}",
                        old.environment[field], current.environment[field]
                    );
                }
            }
        }
        Ok(Some(Run {
            current,
            previous,
            destination,
        }))
    }
}

impl Run {
    pub fn finish(mut self, mut result: Value) -> Result<()> {
        if let Some(input) = result.get_mut("input").and_then(Value::as_object_mut) {
            input.remove("root");
        }
        self.current.result = result;
        if let Some(p) = self.destination {
            fs::create_dir_all(p.parent().unwrap())?;
            let mut file = File::create_new(&p)?;
            let mut bytes = serde_json::to_vec_pretty(&self.current)?;
            bytes.push(b'\n');
            std::io::Write::write_all(&mut file, &bytes)?;
            eprintln!("saved {}", p.display());
        }
        if let Some(old) = self.previous {
            eprintln!(
                "\n{} vs {}\n{:<54} {:>12} {:>12} {:>9}",
                old.profile, old.environment["commit"], "metric", "baseline", "current", "delta"
            );
            let mut differences = vec![];
            compare(
                "",
                &old.result,
                &self.current.result,
                false,
                &mut differences,
            );
            for diff in &differences {
                eprintln!("result changed: {diff}");
            }
            ensure!(
                differences.is_empty(),
                "{} result differences; inspect before comparing performance",
                differences.len()
            );
        }
        Ok(())
    }
}

fn compare(path: &str, old: &Value, new: &Value, metric: bool, differences: &mut Vec<String>) {
    if let (Some(a), Some(b)) = (old.as_object(), new.as_object()) {
        for key in a.keys().chain(b.keys().filter(|k| !a.contains_key(*k))) {
            if key == "growth" || key == "store_bytes_by_path" {
                continue;
            }
            let label = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            let measured = metric
                || [
                    "_ms",
                    "_seconds",
                    "_bytes",
                    "_kib",
                    "_per_second",
                    "write_amplification",
                ]
                .iter()
                .any(|suffix| key.ends_with(suffix));
            match (a.get(key), b.get(key)) {
                (Some(x), Some(y)) => compare(&label, x, y, measured, differences),
                _ => differences.push(format!("{label}: missing from one run")),
            }
        }
    } else if metric && let (Some(x), Some(y)) = (old.as_f64(), new.as_f64()) {
        let delta = if x == 0. {
            "n/a".to_string()
        } else {
            format!("{:+.1}%", 100. * (y / x - 1.))
        };
        eprintln!("{path:<54} {x:>12.3} {y:>12.3} {delta:>9}");
    } else if old != new {
        differences.push(format!("{path}: {old} -> {new}"));
    }
}
