use std::{
    ffi::OsString,
    fmt,
    path::{Path, PathBuf},
    str::FromStr,
    sync::Arc,
    time::Instant,
};

use anyhow::{Context, anyhow, ensure};

use crate::{
    operations::cold::{ArchiveConfig, DEFAULT_HOT_RETENTION_DAYS, DEFAULT_MAX_OPEN_DAYS},
    recording::policy::{
        CaptureConfig, CaptureMode, CaptureStateReason, DEFAULT_MAX_GIB, ensure_disjoint_pair,
        validate_disjoint_dir,
    },
};

pub const DEFAULT_ADDRESS: &str = "127.0.0.1:3055";
pub const DEFAULT_API_PREFIX: &str = "/api";
pub const DEFAULT_DATA_DIR: &str = "data";
pub const DEFAULT_BASEMAP_PMTILES: &str = "/data/basemap.pmtiles";
pub const DEFAULT_MAP_GLYPHS_DIR: &str = "/assets/glyphs";

const GIB: u64 = 1024 * 1024 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ServerConfig {
    pub address: String,
    pub api_prefix: String,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            address: DEFAULT_ADDRESS.to_owned(),
            api_prefix: DEFAULT_API_PREFIX.to_owned(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MapAssetsConfig {
    pub basemap_pmtiles: PathBuf,
    pub glyphs_dir: PathBuf,
}

impl Default for MapAssetsConfig {
    fn default() -> Self {
        Self {
            basemap_pmtiles: PathBuf::from(DEFAULT_BASEMAP_PMTILES),
            glyphs_dir: PathBuf::from(DEFAULT_MAP_GLYPHS_DIR),
        }
    }
}

pub type NjtTokenCache = Arc<tokio::sync::Mutex<Option<(String, Instant)>>>;

#[derive(Clone)]
pub struct ProviderConfig {
    pub mta_oba_api_key: String,
    pub njt_username: String,
    pub njt_password: String,
    pub njt_token: NjtTokenCache,
}

impl PartialEq for ProviderConfig {
    fn eq(&self, other: &Self) -> bool {
        self.mta_oba_api_key == other.mta_oba_api_key
            && self.njt_username == other.njt_username
            && self.njt_password == other.njt_password
    }
}

impl Eq for ProviderConfig {}

#[cfg(test)]
impl ProviderConfig {
    pub fn for_test() -> Self {
        Self {
            mta_oba_api_key: "test-key".into(),
            njt_username: "test-user".into(),
            njt_password: "test-password".into(),
            njt_token: NjtTokenCache::default(),
        }
    }
}

impl fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("mta_oba_api_key", &"<redacted>")
            .field("njt_username", &"<redacted>")
            .field("njt_password", &"<redacted>")
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub server: ServerConfig,
    pub data_dir: PathBuf,
    pub map_assets: MapAssetsConfig,
    pub providers: ProviderConfig,
    pub archive: Option<ArchiveConfig>,
    pub capture: Result<CaptureConfig, (CaptureStateReason, String)>,
}

impl AppConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_lookup(|key| std::env::var_os(key))
    }

    pub fn from_lookup(lookup: impl Fn(&str) -> Option<OsString>) -> anyhow::Result<Self> {
        let server = ServerConfig {
            address: optional_string(&lookup, "TRAINSTATUS_ADDRESS")?
                .unwrap_or_else(|| DEFAULT_ADDRESS.to_owned()),
            api_prefix: parse_api_prefix(&lookup)?,
        };
        let data_dir = optional_path(&lookup, "TRAINSTATUS_DATA_DIR")
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
        let map_assets = MapAssetsConfig {
            basemap_pmtiles: optional_path(&lookup, "TRAINSTATUS_BASEMAP_PMTILES")
                .unwrap_or_else(|| PathBuf::from(DEFAULT_BASEMAP_PMTILES)),
            glyphs_dir: optional_path(&lookup, "TRAINSTATUS_MAP_GLYPHS_DIR")
                .unwrap_or_else(|| PathBuf::from(DEFAULT_MAP_GLYPHS_DIR)),
        };
        let providers = ProviderConfig {
            mta_oba_api_key: required_string(&lookup, "TRAINSTATUS_MTA_OBA_API_KEY")?,
            njt_username: required_string(&lookup, "TRAINSTATUS_NJT_USERNAME")?,
            njt_password: required_string(&lookup, "TRAINSTATUS_NJT_PASSWORD")?,
            njt_token: NjtTokenCache::default(),
        };
        let archive = parse_archive_config(&lookup)?;
        let capture = parse_capture_config(
            &lookup,
            &data_dir,
            archive.as_ref().map(|cfg| cfg.root.as_path()),
        );

        Ok(Self {
            server,
            data_dir,
            map_assets,
            providers,
            archive,
            capture,
        })
    }
}

pub fn api_prefix_from_env() -> anyhow::Result<String> {
    parse_api_prefix(|key| std::env::var_os(key))
}

pub fn prefixed_path(prefix: &str, path: &str) -> String {
    if prefix == "/" {
        return format!("/{}", path.trim_start_matches('/'));
    }

    format!(
        "{}/{}",
        prefix.trim_end_matches('/'),
        path.trim_start_matches('/')
    )
}

fn parse_api_prefix(lookup: impl Fn(&str) -> Option<OsString>) -> anyhow::Result<String> {
    let raw = optional_string(&lookup, "TRAINSTATUS_API_PREFIX")?
        .unwrap_or_else(|| DEFAULT_API_PREFIX.to_owned());
    Ok(normalize_api_prefix(&raw))
}

fn normalize_api_prefix(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "/" {
        return "/".into();
    }
    format!("/{}", trimmed.trim_matches('/'))
}

fn optional_string(
    lookup: &impl Fn(&str) -> Option<OsString>,
    key: &str,
) -> anyhow::Result<Option<String>> {
    let Some(raw) = lookup(key) else {
        return Ok(None);
    };
    let text = raw
        .into_string()
        .map_err(|_| anyhow!("{key} must be valid UTF-8"))?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(trimmed.to_owned()))
}

fn required_string(
    lookup: &impl Fn(&str) -> Option<OsString>,
    key: &str,
) -> anyhow::Result<String> {
    optional_string(lookup, key)?.ok_or_else(|| anyhow!("{key} must be set"))
}

fn optional_path(lookup: &impl Fn(&str) -> Option<OsString>, key: &str) -> Option<PathBuf> {
    let raw = lookup(key)?;
    if let Some(text) = raw.to_str() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return None;
        }
        return Some(PathBuf::from(trimmed));
    }
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn optional_parsed<T>(
    lookup: &impl Fn(&str) -> Option<OsString>,
    key: &str,
) -> anyhow::Result<Option<T>>
where
    T: FromStr,
    T::Err: std::error::Error + Send + Sync + 'static,
{
    let Some(value) = optional_string(lookup, key)? else {
        return Ok(None);
    };
    let parsed = value
        .parse::<T>()
        .with_context(|| format!("invalid {key} `{value}`"))?;
    Ok(Some(parsed))
}

fn parse_archive_config(
    lookup: &impl Fn(&str) -> Option<OsString>,
) -> anyhow::Result<Option<ArchiveConfig>> {
    let Some(root) = optional_path(lookup, "TRAINSTATUS_ARCHIVE_DIR") else {
        for key in [
            "TRAINSTATUS_HOT_RETENTION_DAYS",
            "TRAINSTATUS_COLD_CACHE_OPEN",
        ] {
            ensure!(
                optional_string(lookup, key)?.is_none(),
                "TRAINSTATUS_ARCHIVE_DIR must be set when {key} is configured"
            );
        }
        return Ok(None);
    };
    let hot_retention_days = optional_parsed::<u32>(lookup, "TRAINSTATUS_HOT_RETENTION_DAYS")?
        .unwrap_or(DEFAULT_HOT_RETENTION_DAYS);
    ensure!(
        hot_retention_days >= 1,
        "TRAINSTATUS_HOT_RETENTION_DAYS must be at least 1"
    );
    let max_open_days = optional_parsed::<u64>(lookup, "TRAINSTATUS_COLD_CACHE_OPEN")?
        .unwrap_or(DEFAULT_MAX_OPEN_DAYS);
    ensure!(
        max_open_days >= 1,
        "TRAINSTATUS_COLD_CACHE_OPEN must be at least 1"
    );
    Ok(Some(ArchiveConfig {
        root,
        hot_retention_days,
        max_open_days,
    }))
}

fn parse_capture_config(
    lookup: &impl Fn(&str) -> Option<OsString>,
    data_dir: &Path,
    archive_dir: Option<&Path>,
) -> Result<CaptureConfig, (CaptureStateReason, String)> {
    let mode_raw = optional_string(lookup, "TRAINSTATUS_CAPTURE_MODE")
        .map_err(|err| (CaptureStateReason::InvalidConfig, err.to_string()))?
        .unwrap_or_else(|| "off".to_owned());
    let mode =
        CaptureMode::from_str(&mode_raw).map_err(|msg| (CaptureStateReason::InvalidConfig, msg))?;
    match mode {
        CaptureMode::Off => Ok(CaptureConfig::Disabled),
        CaptureMode::Failures => {
            let (dir, max_bytes) = capture_storage(lookup, data_dir, archive_dir)?;
            Ok(CaptureConfig::Failures { dir, max_bytes })
        }
        CaptureMode::All => {
            let (dir, max_bytes) = capture_storage(lookup, data_dir, archive_dir)?;
            Ok(CaptureConfig::All { dir, max_bytes })
        }
    }
}

fn capture_storage(
    lookup: &impl Fn(&str) -> Option<OsString>,
    data_dir: &Path,
    archive_dir: Option<&Path>,
) -> Result<(PathBuf, u64), (CaptureStateReason, String)> {
    let dir = optional_path(lookup, "TRAINSTATUS_CAPTURE_DIR").ok_or_else(|| {
        (
            CaptureStateReason::InvalidConfig,
            "TRAINSTATUS_CAPTURE_DIR must be set when capture mode is enabled".into(),
        )
    })?;
    let max_gib = optional_parsed::<u64>(lookup, "TRAINSTATUS_CAPTURE_MAX_GIB")
        .map_err(|err| (CaptureStateReason::InvalidConfig, format!("{err:#}")))?
        .unwrap_or(DEFAULT_MAX_GIB);
    let max_bytes = max_gib
        .checked_mul(GIB)
        .filter(|&bytes| bytes > 0)
        .ok_or_else(|| {
            (
                CaptureStateReason::InvalidConfig,
                "TRAINSTATUS_CAPTURE_MAX_GIB must be a positive integer".into(),
            )
        })?;
    if let Some(archive_dir) = archive_dir {
        ensure_disjoint_pair(&dir, archive_dir, "TRAINSTATUS_ARCHIVE_DIR")?;
    }
    let dir = validate_disjoint_dir(&dir, data_dir)?;
    Ok((dir, max_bytes))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        ffi::OsString,
        fs,
        path::{Path, PathBuf},
    };

    use uuid::Uuid;

    use super::{
        AppConfig, DEFAULT_ADDRESS, DEFAULT_API_PREFIX, DEFAULT_BASEMAP_PMTILES, DEFAULT_DATA_DIR,
        DEFAULT_MAP_GLYPHS_DIR, ProviderConfig, normalize_api_prefix, prefixed_path,
    };
    use crate::{
        operations::cold::{DEFAULT_HOT_RETENTION_DAYS, DEFAULT_MAX_OPEN_DAYS},
        recording::policy::{CaptureConfig, CaptureStateReason, DEFAULT_MAX_GIB},
    };

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("trainstatus-cfg-{label}-{}", Uuid::now_v7()));
            fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn base_env() -> HashMap<&'static str, OsString> {
        HashMap::from([
            ("TRAINSTATUS_MTA_OBA_API_KEY", OsString::from("oba-secret")),
            ("TRAINSTATUS_NJT_USERNAME", OsString::from("njt-user")),
            ("TRAINSTATUS_NJT_PASSWORD", OsString::from("njt-pass")),
        ])
    }

    fn lookup_from<'a>(
        env: &'a HashMap<&'static str, OsString>,
    ) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |key| env.get(key).cloned()
    }

    #[test]
    fn defaults_and_secret_redaction() {
        let env = base_env();
        let config = AppConfig::from_lookup(lookup_from(&env)).expect("valid config");
        assert_eq!(config.server.address, DEFAULT_ADDRESS);
        assert_eq!(config.server.api_prefix, DEFAULT_API_PREFIX);
        assert_eq!(config.data_dir, PathBuf::from(DEFAULT_DATA_DIR));
        assert_eq!(
            config.map_assets.basemap_pmtiles,
            PathBuf::from(DEFAULT_BASEMAP_PMTILES)
        );
        assert_eq!(
            config.map_assets.glyphs_dir,
            PathBuf::from(DEFAULT_MAP_GLYPHS_DIR)
        );
        assert!(config.archive.is_none());
        let capture = config.capture.expect("capture disabled by default");
        assert_eq!(capture, CaptureConfig::Disabled);

        let debug = format!("{:?}", config.providers);
        assert!(!debug.contains("oba-secret"));
        assert!(!debug.contains("njt-user"));
        assert!(!debug.contains("njt-pass"));
        assert!(debug.contains("<redacted>"));
        assert_eq!(
            config.providers,
            ProviderConfig {
                mta_oba_api_key: "oba-secret".into(),
                njt_username: "njt-user".into(),
                njt_password: "njt-pass".into(),
                njt_token: super::NjtTokenCache::default(),
            }
        );
    }

    #[test]
    fn missing_or_blank_credentials_fail_with_var_name() {
        for key in [
            "TRAINSTATUS_MTA_OBA_API_KEY",
            "TRAINSTATUS_NJT_USERNAME",
            "TRAINSTATUS_NJT_PASSWORD",
        ] {
            let mut missing = base_env();
            missing.remove(key);
            let err = AppConfig::from_lookup(lookup_from(&missing)).unwrap_err();
            assert!(
                err.to_string().contains(key),
                "expected error mentioning {key}, got: {err}"
            );

            let mut blank = base_env();
            blank.insert(key, OsString::from("   "));
            let err = AppConfig::from_lookup(lookup_from(&blank)).unwrap_err();
            assert!(
                err.to_string().contains(key),
                "expected error mentioning {key}, got: {err}"
            );
        }
    }

    #[test]
    fn blank_optional_values_fall_back_to_defaults() {
        let mut env = base_env();
        env.insert("TRAINSTATUS_ADDRESS", OsString::from("   "));
        env.insert("TRAINSTATUS_API_PREFIX", OsString::from(""));
        env.insert("TRAINSTATUS_DATA_DIR", OsString::from(""));
        env.insert("TRAINSTATUS_BASEMAP_PMTILES", OsString::from(""));
        env.insert("TRAINSTATUS_MAP_GLYPHS_DIR", OsString::from(""));
        let config = AppConfig::from_lookup(lookup_from(&env)).expect("valid config");
        assert_eq!(config.server.address, DEFAULT_ADDRESS);
        assert_eq!(config.server.api_prefix, DEFAULT_API_PREFIX);
        assert_eq!(config.data_dir, PathBuf::from(DEFAULT_DATA_DIR));
        assert_eq!(
            config.map_assets.basemap_pmtiles,
            PathBuf::from(DEFAULT_BASEMAP_PMTILES)
        );
        assert_eq!(
            config.map_assets.glyphs_dir,
            PathBuf::from(DEFAULT_MAP_GLYPHS_DIR)
        );
    }

    #[test]
    fn api_prefix_normalization_and_prefixed_path() {
        for (raw, expected) in [
            ("", "/"),
            ("/", "/"),
            ("api", "/api"),
            ("/v2/", "/v2"),
            ("foo/bar", "/foo/bar"),
        ] {
            assert_eq!(normalize_api_prefix(raw), expected);
        }
        assert_eq!(prefixed_path("/", "v1"), "/v1");
        assert_eq!(prefixed_path("/api", "v1"), "/api/v1");
        assert_eq!(prefixed_path("/api/", "/map"), "/api/map");
    }

    #[test]
    fn archive_config_defaults_overrides_and_validation() {
        let mut env = base_env();
        env.insert("TRAINSTATUS_ARCHIVE_DIR", OsString::from("/archive"));
        let archive = AppConfig::from_lookup(lookup_from(&env))
            .expect("valid archive config")
            .archive
            .expect("archive enabled");
        assert_eq!(archive.root, PathBuf::from("/archive"));
        assert_eq!(archive.hot_retention_days, DEFAULT_HOT_RETENTION_DAYS);
        assert_eq!(archive.max_open_days, DEFAULT_MAX_OPEN_DAYS);

        env.insert("TRAINSTATUS_HOT_RETENTION_DAYS", OsString::from("14"));
        env.insert("TRAINSTATUS_COLD_CACHE_OPEN", OsString::from("16"));
        let archive = AppConfig::from_lookup(lookup_from(&env))
            .expect("valid archive overrides")
            .archive
            .expect("archive enabled");
        assert_eq!(archive.hot_retention_days, 14);
        assert_eq!(archive.max_open_days, 16);

        let invalid_cases = [
            ("TRAINSTATUS_HOT_RETENTION_DAYS", "0"),
            ("TRAINSTATUS_COLD_CACHE_OPEN", "0"),
            ("TRAINSTATUS_HOT_RETENTION_DAYS", "xyz"),
            ("TRAINSTATUS_COLD_CACHE_OPEN", "-1"),
        ];
        for (key, value) in invalid_cases {
            let mut bad = env.clone();
            bad.insert(key, OsString::from(value));
            assert!(
                AppConfig::from_lookup(lookup_from(&bad)).is_err(),
                "expected error for {key}={value}"
            );
        }

        for key in [
            "TRAINSTATUS_HOT_RETENTION_DAYS",
            "TRAINSTATUS_COLD_CACHE_OPEN",
        ] {
            let mut without_dir = base_env();
            without_dir.insert(key, OsString::from("4"));
            let err = AppConfig::from_lookup(lookup_from(&without_dir)).unwrap_err();
            assert!(
                err.to_string().contains("TRAINSTATUS_ARCHIVE_DIR")
                    && err.to_string().contains(key),
                "expected error naming TRAINSTATUS_ARCHIVE_DIR and {key}, got: {err}"
            );

            without_dir.insert(key, OsString::from("   "));
            assert!(
                AppConfig::from_lookup(lookup_from(&without_dir))
                    .unwrap()
                    .archive
                    .is_none(),
                "blank {key} should be ignored when TRAINSTATUS_ARCHIVE_DIR is unset"
            );
        }
    }

    #[test]
    fn capture_config_is_fail_open_and_validates_disjoint_dir() {
        let dir = TempDir::new("capture");
        let data_dir = dir.path().join("data");
        let capture_dir = dir.path().join("capture");
        fs::create_dir_all(&data_dir).expect("create data dir");

        let mut env = base_env();
        env.insert("TRAINSTATUS_DATA_DIR", data_dir.as_os_str().to_owned());

        env.insert("TRAINSTATUS_CAPTURE_MODE", OsString::from("bogus"));
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("invalid capture stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);

        env.insert("TRAINSTATUS_CAPTURE_MODE", OsString::from("all"));
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("missing capture dir stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);

        env.insert(
            "TRAINSTATUS_CAPTURE_DIR",
            capture_dir.as_os_str().to_owned(),
        );
        env.insert("TRAINSTATUS_CAPTURE_MAX_GIB", OsString::from("0"));
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("zero max_gib stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);

        env.insert("TRAINSTATUS_CAPTURE_MAX_GIB", OsString::from("notanumber"));
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("bad max_gib stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);

        let nested = data_dir.join("capture");
        env.insert("TRAINSTATUS_CAPTURE_DIR", nested.as_os_str().to_owned());
        env.remove("TRAINSTATUS_CAPTURE_MAX_GIB");
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("nested capture dir stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);
        assert!(
            !nested.exists(),
            "disjointness check must not create capture dir on failure"
        );

        let archive_dir = dir.path().join("archive");
        let nested_in_archive = archive_dir.join("capture");
        env.insert(
            "TRAINSTATUS_ARCHIVE_DIR",
            archive_dir.as_os_str().to_owned(),
        );
        env.insert(
            "TRAINSTATUS_CAPTURE_DIR",
            nested_in_archive.as_os_str().to_owned(),
        );
        let err = AppConfig::from_lookup(lookup_from(&env))
            .expect("archive-overlapping capture dir stays fail-open")
            .capture
            .unwrap_err();
        assert_eq!(err.0, CaptureStateReason::InvalidConfig);
        assert!(!nested_in_archive.exists());
        env.remove("TRAINSTATUS_ARCHIVE_DIR");

        env.insert(
            "TRAINSTATUS_CAPTURE_DIR",
            capture_dir.as_os_str().to_owned(),
        );
        let capture = AppConfig::from_lookup(lookup_from(&env))
            .expect("valid capture config")
            .capture
            .expect("capture enabled");
        let dir = capture_dir.canonicalize().unwrap();
        assert_eq!(
            capture,
            CaptureConfig::All {
                dir: dir.clone(),
                max_bytes: DEFAULT_MAX_GIB * 1024 * 1024 * 1024,
            }
        );

        env.insert("TRAINSTATUS_CAPTURE_MODE", OsString::from("failures"));
        env.insert("TRAINSTATUS_CAPTURE_MAX_GIB", OsString::from("2"));
        let capture = AppConfig::from_lookup(lookup_from(&env))
            .unwrap()
            .capture
            .unwrap();
        assert_eq!(
            capture,
            CaptureConfig::Failures {
                dir,
                max_bytes: 2 * 1024 * 1024 * 1024
            }
        );
    }
}
