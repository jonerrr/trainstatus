use anyhow::Context;
use backend::feed::FeedMessage;
use backend::source::Source;
use prost::Message;
use serde::{Deserialize, Serialize};
use std::{
    fmt,
    path::{Path, PathBuf},
};

pub mod audit;
pub mod daily;
pub mod failures;
pub mod replay;
pub mod window;
pub mod workload;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FixtureKind {
    Static,
    Realtime,
    Alerts,
}

impl FixtureKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Static => "static",
            Self::Realtime => "realtime",
            Self::Alerts => "alerts",
        }
    }
}

impl fmt::Display for FixtureKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixturePayload {
    pub name: String,
    pub path: String,
    pub format: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FixtureManifest {
    pub source: Source,
    pub kind: FixtureKind,
    pub scenario: String,
    #[serde(default)]
    pub payloads: Vec<FixturePayload>,
    #[serde(default)]
    pub notes: Option<String>,
}

impl FixtureManifest {
    pub fn fixture_dir(&self, root: &Path) -> PathBuf {
        root.join(self.source.as_str())
            .join(self.kind.as_str())
            .join(&self.scenario)
    }

    pub fn raw_path(&self, root: &Path, payload_name: &str) -> anyhow::Result<PathBuf> {
        let payload = self
            .payloads
            .iter()
            .find(|payload| payload.name == payload_name)
            .with_context(|| {
                format!(
                    "fixture {}/{}/{} has no payload named {}",
                    self.source, self.kind, self.scenario, payload_name
                )
            })?;

        Ok(self.fixture_dir(root).join(&payload.path))
    }
}

pub fn load_manifest(path: &Path) -> anyhow::Result<FixtureManifest> {
    let content = std::fs::read_to_string(path)
        .with_context(|| format!("failed to read fixture manifest {}", path.display()))?;
    serde_json::from_str(&content)
        .with_context(|| format!("failed to parse fixture manifest {}", path.display()))
}

pub fn discover_manifests(root: &Path) -> anyhow::Result<Vec<(PathBuf, FixtureManifest)>> {
    fn visit(dir: &Path, manifests: &mut Vec<(PathBuf, FixtureManifest)>) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(dir)
            .with_context(|| format!("failed to read fixture dir {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                visit(&path, manifests)?;
            } else if path.file_name().and_then(|name| name.to_str()) == Some("manifest.json") {
                manifests.push((path.clone(), load_manifest(&path)?));
            }
        }

        Ok(())
    }

    let mut manifests = Vec::new();
    if root.exists() {
        visit(root, &mut manifests)?;
    }
    manifests.sort_by(|(_, a), (_, b)| {
        (a.source.as_str(), a.kind, a.scenario.as_str()).cmp(&(
            b.source.as_str(),
            b.kind,
            b.scenario.as_str(),
        ))
    });
    Ok(manifests)
}

pub fn load_manifest_for(
    root: &Path,
    source: Source,
    kind: FixtureKind,
    scenario: &str,
) -> anyhow::Result<FixtureManifest> {
    load_manifest(
        &root
            .join(source.as_str())
            .join(kind.as_str())
            .join(scenario)
            .join("manifest.json"),
    )
}

pub fn read_payload(
    root: &Path,
    manifest: &FixtureManifest,
    payload_name: &str,
) -> anyhow::Result<Vec<u8>> {
    let path = manifest.raw_path(root, payload_name)?;
    std::fs::read(&path).with_context(|| format!("failed to read payload {}", path.display()))
}

pub fn read_json_payload(
    root: &Path,
    manifest: &FixtureManifest,
    payload_name: &str,
) -> anyhow::Result<serde_json::Value> {
    let bytes = read_payload(root, manifest, payload_name)?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("failed to parse JSON payload {payload_name}"))
}

pub fn read_gtfs_realtime_payload(
    root: &Path,
    manifest: &FixtureManifest,
    payload_name: &str,
) -> anyhow::Result<FeedMessage> {
    let bytes = read_payload(root, manifest, payload_name)?;
    FeedMessage::decode(&bytes[..])
        .with_context(|| format!("failed to decode GTFS-RT payload {payload_name}"))
}

pub fn verify_manifest_payloads(root: &Path, manifest: &FixtureManifest) -> anyhow::Result<()> {
    for payload in &manifest.payloads {
        let path = manifest.raw_path(root, &payload.name)?;
        let bytes = std::fs::read(&path)
            .with_context(|| format!("failed to read payload {}", path.display()))?;
        match payload.format.as_str() {
            "json" | "geojson" => {
                serde_json::from_slice::<serde_json::Value>(&bytes)
                    .with_context(|| format!("failed to parse JSON payload {}", path.display()))?;
            }
            "gtfs_realtime_protobuf" => {
                FeedMessage::decode(&bytes[..]).with_context(|| {
                    format!("failed to decode GTFS-RT payload {}", path.display())
                })?;
            }
            "zip" => {
                if bytes.is_empty() {
                    anyhow::bail!("zip payload is empty: {}", path.display());
                }
            }
            other => anyhow::bail!("unsupported payload format {other} for {}", path.display()),
        }
    }

    Ok(())
}

/// Prepare an offline artifact next to its destination so publication is a rename.
pub struct Staging {
    pub path: PathBuf,
    output: PathBuf,
}

impl Staging {
    pub fn new(output: &Path) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !output.try_exists()?,
            "{} must be a new path",
            output.display()
        );
        let parent = output
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let path = parent.join(format!(".trainstatus-export-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir(&path).with_context(|| format!("create {}", path.display()))?;
        Ok(Self {
            path,
            output: output.to_owned(),
        })
    }

    pub fn install(self) -> anyhow::Result<()> {
        anyhow::ensure!(
            !self.output.try_exists()?,
            "{} must be a new path",
            self.output.display()
        );
        std::fs::rename(&self.path, &self.output)
            .with_context(|| format!("install {}", self.output.display()))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
