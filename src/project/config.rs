use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use validator::{Validate, ValidationError};

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LocalCacheConfig {
    #[serde(default = "bool_true_default")]
    pub enabled: bool,
    pub path: Option<PathBuf>,
    /// Compression level for cache archives (0-19, where 0=no compression, 1=fastest, 19=best compression)
    /// Default: 1 for local cache (optimized for speed)
    #[serde(
        default = "compression_level_local_default",
        rename = "compressionLevel"
    )]
    pub compression_level: i32,
}

impl Default for LocalCacheConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: None,
            compression_level: compression_level_local_default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RemoteCacheConfig {
    #[serde(default = "bool_true_default")]
    pub enabled: bool,
    pub s3: Option<S3CacheConfig>,
    pub gcs: Option<GcsCacheConfig>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct S3CacheConfig {
    pub bucket: String,
    pub region: Option<String>,
    /// Compression level for S3 cache archives (0-19, where 0=no compression, 1=fastest, 19=best compression)
    /// Default: 3 for remote cache (balanced speed/size for network transfer)
    #[serde(
        default = "compression_level_remote_default",
        rename = "compressionLevel"
    )]
    pub compression_level: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GcsCacheConfig {
    pub bucket: String,
    /// Compression level for GCS cache archives (0-19, where 0=no compression, 1=fastest, 19=best compression)
    /// Default: 3 for remote cache (balanced speed/size for network transfer)
    #[serde(
        default = "compression_level_remote_default",
        rename = "compressionLevel"
    )]
    pub compression_level: i32,
}

#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
pub struct CacheConfig {
    #[serde(default)]
    pub local: LocalCacheConfig,

    #[serde(default, with = "serde_yaml::with::singleton_map")]
    pub remotes: Option<RemoteCacheConfig>,

    #[validate(custom(function = "validate_order"))]
    #[serde(default)]
    pub order: Vec<String>,
}

impl Default for CacheConfig {
    fn default() -> Self {
        println!("Using default cache config");
        Self {
            local: LocalCacheConfig::default(),
            remotes: None,
            order: vec![],
        }
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UpdateConfig {
    #[serde(default = "bool_true_default")]
    pub enabled: bool,

    #[serde(default = "update_check_interval_default")]
    pub check_interval_days: u64,

    #[serde(default)]
    pub prerelease: bool,
}

impl Default for UpdateConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            check_interval_days: update_check_interval_default(),
            prerelease: false,
        }
    }
}

fn validate_order(value: &[String]) -> Result<(), ValidationError> {
    let valid = value
        .iter()
        .all(|v| matches!(v.as_str(), "local" | "s3" | "gcs"));
    if !valid {
        Err(ValidationError::new(
            "string must be one of 'local', 's3' or 'gcs'",
        ))
    } else {
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize, Validate)]
pub struct ToolConfig {
    #[serde(default = "max_parallel_default", rename = "maxParallel")]
    pub max_parallel: usize,

    #[serde(default = "reserved_threads_default", rename = "reservedThreads")]
    pub reserved_threads: usize,

    #[serde(default, rename = "fastFail")]
    pub fast_fail: bool,

    #[serde(default)]
    pub verbose: bool,

    #[serde(default)]
    #[validate(nested)]
    pub cache: CacheConfig,

    #[serde(default, rename = "cleanEnvironment")]
    pub clean_environment: bool,

    #[serde(default)]
    pub update: UpdateConfig,

    /// The minimum version of bake required to work with this project configuration.
    /// This helps detect configuration mismatches due to breaking changes.
    #[serde(default, rename = "minVersion")]
    pub min_version: Option<String>,
}

impl ToolConfig {
    /// Calculate effective max_parallel based on both max_parallel and reserved_threads.
    /// This should be used at runtime to get the actual parallelism considering reserved threads.
    pub fn effective_max_parallel(&self) -> usize {
        let available = std::thread::available_parallelism().unwrap().get();
        let available_minus_reserved = available.saturating_sub(self.reserved_threads);

        // Take the minimum of user-configured max_parallel and available threads minus reserved,
        // but never below 1 so the scheduler always has a permit to hand out.
        std::cmp::min(self.max_parallel, available_minus_reserved).max(1)
    }

    /// Capacity of this bake process in cores: `effective_max_parallel`, lowered to an
    /// inherited `BAKE_CPUS` value when one is set. The caller passes the variable's value
    /// in; this function does not read the environment.
    ///
    /// Returns an error naming `BAKE_CPUS` and its value unless the value is plain ASCII
    /// digits forming a whole number of at least 1.
    pub fn process_capacity(&self, inherited_bake_cpus: Option<&str>) -> Result<usize, String> {
        let effective = self.effective_max_parallel();
        match inherited_bake_cpus {
            Some(raw) => Ok(parse_bake_cpus(raw)?.min(effective)),
            None => Ok(effective),
        }
    }
}

/// Parse a `BAKE_CPUS` value: plain ASCII digits forming a whole number of at least 1.
fn parse_bake_cpus(raw: &str) -> Result<usize, String> {
    match raw.parse::<usize>() {
        Ok(cpus) if cpus >= 1 && raw.bytes().all(|b| b.is_ascii_digit()) => Ok(cpus),
        _ => Err(format!(
            "BAKE_CPUS must be a whole number of at least 1, got {raw:?}"
        )),
    }
}

/// Overcommit factor used when the user settings file does not set one.
const DEFAULT_OVERCOMMIT_FACTOR: f64 = 1.5;

/// Whether this bake process takes machine slots, resolved once at start from the
/// environment and the user settings file `~/.bake/config.yaml`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum MachineSettings {
    /// The process takes no machine slots: it was started by a parent bake (inherited
    /// `BAKE_CPUS`), the user opted out with `BAKE_NO_MACHINE_LIMIT`, or the settings
    /// file sets `machineLimit: off`.
    NoSlots,
    /// The process takes machine slots. `machine_limit` is the most CPU cores that may be
    /// granted at once to recipe commands across every bake process of this OS user on this
    /// machine, other than by idle admission. `overcommit_factor` is the multiple of the
    /// machine limit that the total of CPU grants may reach through idle admission; 1.0
    /// turns idle admission off.
    Slots {
        machine_limit: u32,
        overcommit_factor: f64,
    },
}

/// Raw shape of `~/.bake/config.yaml`. Each value is validated as it is deserialized, so a
/// refusal names the setting, the value the user wrote and its line.
#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct UserSettingsFile {
    machine_limit: Option<MachineLimitSetting>,
    overcommit_factor: Option<OvercommitFactorSetting>,
}

/// A valid `machineLimit` value: a whole number of at least 1, or lower-case `off`.
enum MachineLimitSetting {
    Off,
    Cores(u32),
}

impl MachineLimitSetting {
    fn validate(value: serde_yaml::Value) -> Result<Self, String> {
        match &value {
            serde_yaml::Value::String(s) if s == "off" => return Ok(Self::Off),
            serde_yaml::Value::Number(n) => {
                if let Some(Ok(limit)) = n.as_u64().map(u32::try_from)
                    && limit >= 1
                {
                    return Ok(Self::Cores(limit));
                }
            }
            _ => {}
        }
        Err(format!(
            "must be a whole number of at least 1 or off, got {}",
            describe(&value)
        ))
    }
}

impl<'de> Deserialize<'de> for MachineLimitSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Validated(Self::validate))
    }
}

/// A valid `overcommitFactor` value: a finite number of at least 1.0.
struct OvercommitFactorSetting(f64);

impl OvercommitFactorSetting {
    fn validate(value: serde_yaml::Value) -> Result<Self, String> {
        match value.as_f64() {
            Some(factor) if value.is_number() && factor.is_finite() && factor >= 1.0 => {
                Ok(Self(factor))
            }
            _ => Err(format!(
                "must be a finite number of at least 1.0, got {}",
                describe(&value)
            )),
        }
    }
}

impl<'de> Deserialize<'de> for OvercommitFactorSetting {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Validated(Self::validate))
    }
}

/// Visits any YAML value and passes it to a validation function. The refusal is raised
/// inside the visit, where serde_yaml still knows the value's position and adds its line.
struct Validated<T>(fn(serde_yaml::Value) -> Result<T, String>);

impl<T> Validated<T> {
    fn check<E: serde::de::Error>(self, value: serde_yaml::Value) -> Result<T, E> {
        (self.0)(value).map_err(E::custom)
    }
}

impl<'de, T> serde::de::Visitor<'de> for Validated<T> {
    type Value = T;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a YAML value")
    }

    fn visit_bool<E: serde::de::Error>(self, v: bool) -> Result<T, E> {
        self.check(serde_yaml::Value::Bool(v))
    }

    fn visit_i64<E: serde::de::Error>(self, v: i64) -> Result<T, E> {
        self.check(serde_yaml::Value::Number(v.into()))
    }

    fn visit_u64<E: serde::de::Error>(self, v: u64) -> Result<T, E> {
        self.check(serde_yaml::Value::Number(v.into()))
    }

    fn visit_f64<E: serde::de::Error>(self, v: f64) -> Result<T, E> {
        self.check(serde_yaml::Value::Number(v.into()))
    }

    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<T, E> {
        self.check(serde_yaml::Value::String(v.to_owned()))
    }

    fn visit_unit<E: serde::de::Error>(self) -> Result<T, E> {
        self.check(serde_yaml::Value::Null)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, seq: A) -> Result<T, A::Error> {
        let value =
            serde_yaml::Value::deserialize(serde::de::value::SeqAccessDeserializer::new(seq))?;
        self.check(value)
    }

    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> Result<T, A::Error> {
        let value =
            serde_yaml::Value::deserialize(serde::de::value::MapAccessDeserializer::new(map))?;
        self.check(value)
    }
}

impl MachineSettings {
    /// Resolve the machine settings. The caller passes in the home directory (as
    /// `dirs::home_dir` returns it), the values of `BAKE_NO_MACHINE_LIMIT` and an inherited
    /// `BAKE_CPUS`, and the machine's available parallelism; this function reads no
    /// environment variables itself.
    ///
    /// An inherited `BAKE_CPUS` is always validated and, when valid, means no machine slots.
    /// Otherwise a non-empty `BAKE_NO_MACHINE_LIMIT` means no machine slots without reading
    /// the settings file. Otherwise `<home>/.bake/config.yaml` is read when present; the
    /// default machine limit is the available parallelism minus one (at least 1) and the
    /// default overcommit factor is 1.5.
    ///
    /// Returns an error naming the problem for an invalid `BAKE_CPUS`, or for a settings
    /// file that cannot be read or parsed, has unknown keys, or holds unusable values.
    pub fn resolve(
        home: Option<&Path>,
        no_machine_limit: Option<&str>,
        inherited_bake_cpus: Option<&str>,
        available_parallelism: usize,
    ) -> Result<Self, String> {
        if let Some(raw) = inherited_bake_cpus {
            parse_bake_cpus(raw)?;
            return Ok(Self::NoSlots);
        }
        if no_machine_limit.is_some_and(|v| !v.is_empty()) {
            return Ok(Self::NoSlots);
        }

        let default_limit =
            u32::try_from(available_parallelism.saturating_sub(1).max(1)).unwrap_or(u32::MAX);
        let Some(home) = home else {
            return Ok(Self::Slots {
                machine_limit: default_limit,
                overcommit_factor: DEFAULT_OVERCOMMIT_FACTOR,
            });
        };
        let path = home.join(".bake").join("config.yaml");
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(format!("Cannot read {}: {e}", path.display())),
        };
        Self::from_file(&content, default_limit)
            .map_err(|e| format!("Invalid user settings in {}: {e}", path.display()))
    }

    /// Parse and validate the settings file content, filling unset values from the
    /// defaults. An empty or comments-only file sets nothing.
    fn from_file(content: &str, default_limit: u32) -> Result<Self, String> {
        let file: Option<UserSettingsFile> =
            serde_yaml::from_str(content).map_err(|e| e.to_string())?;
        let file = file.unwrap_or_default();
        let overcommit_factor = file
            .overcommit_factor
            .map_or(DEFAULT_OVERCOMMIT_FACTOR, |factor| factor.0);
        match file.machine_limit {
            Some(MachineLimitSetting::Off) => Ok(Self::NoSlots),
            Some(MachineLimitSetting::Cores(machine_limit)) => Ok(Self::Slots {
                machine_limit,
                overcommit_factor,
            }),
            None => Ok(Self::Slots {
                machine_limit: default_limit,
                overcommit_factor,
            }),
        }
    }
}

/// Render a YAML value for an error message the way the user wrote it, as near as possible.
fn describe(value: &serde_yaml::Value) -> String {
    serde_yaml::to_string(value)
        .map(|s| s.trim_end().to_string())
        .unwrap_or_else(|_| format!("{value:?}"))
}

impl Default for ToolConfig {
    fn default() -> Self {
        Self {
            max_parallel: max_parallel_default(),
            reserved_threads: reserved_threads_default(),
            fast_fail: false,
            verbose: false,
            cache: CacheConfig::default(),
            clean_environment: false,
            update: UpdateConfig::default(),
            min_version: None,
        }
    }
}

fn bool_true_default() -> bool {
    true
}

fn max_parallel_default() -> usize {
    std::thread::available_parallelism().unwrap().get()
}

fn reserved_threads_default() -> usize {
    1
}

fn update_check_interval_default() -> u64 {
    7 // Default value, you might want to implement a more robust default logic
}

fn compression_level_local_default() -> i32 {
    1 // Default for local cache: fastest compression (optimized for speed)
}

fn compression_level_remote_default() -> i32 {
    3 // Default for remote cache: balanced compression (good speed/size for network transfer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_yaml;
    use std::path::PathBuf;
    use test_case::test_case;

    #[test]
    fn test_local_cache_config_default() {
        let config = LocalCacheConfig::default();
        assert!(config.enabled);
        assert!(config.path.is_none());
        assert_eq!(config.compression_level, 1);
    }

    #[test]
    fn test_local_cache_config_deserialization() {
        let yaml = r#"
enabled: false
path: "/custom/cache/path"
compressionLevel: 0
"#;
        let config: LocalCacheConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(!config.enabled);
        assert_eq!(config.path, Some(PathBuf::from("/custom/cache/path")));
        assert_eq!(config.compression_level, 0);
    }

    #[test]
    fn test_compression_level_defaults() {
        // Test local cache default (optimized for speed)
        let local_config = LocalCacheConfig::default();
        assert_eq!(local_config.compression_level, 1);

        // Test that we can configure different levels
        let yaml = r#"
enabled: true
compressionLevel: 0
"#;
        let config: LocalCacheConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.compression_level, 0);

        // Test level 3 for balanced compression
        let yaml = r#"
enabled: true
compressionLevel: 3
"#;
        let config: LocalCacheConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.compression_level, 3);
    }

    #[test]
    fn test_s3_cache_config_deserialization() {
        let yaml = r#"
bucket: "my-cache-bucket"
region: "us-west-2"
"#;
        let config: S3CacheConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.bucket, "my-cache-bucket");
        assert_eq!(config.region, Some("us-west-2".to_string()));
    }

    #[test]
    fn test_gcs_cache_config_deserialization() {
        let yaml = r#"
bucket: "my-gcs-bucket"
"#;
        let config: GcsCacheConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.bucket, "my-gcs-bucket");
    }

    #[test]
    fn test_cache_config_default() {
        let config = CacheConfig::default();
        assert!(config.local.enabled);
        assert!(config.remotes.is_none());
        assert!(config.order.is_empty());
    }

    #[test]
    fn test_cache_config_with_s3_deserialization() {
        let yaml = r#"
local:
  enabled: true
  path: "/tmp/cache"
remotes:
  s3:
    bucket: "my-s3-cache"
    region: "eu-central-1"
order: ["local", "s3"]
"#;
        let config: CacheConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(config.local.enabled);
        assert_eq!(config.local.path, Some(PathBuf::from("/tmp/cache")));

        let remotes = config.remotes.unwrap();
        assert!(remotes.enabled); // Should default to true
        let s3_config = remotes.s3.unwrap();
        assert_eq!(s3_config.bucket, "my-s3-cache");
        assert_eq!(s3_config.region, Some("eu-central-1".to_string()));

        assert_eq!(config.order, vec!["local", "s3"]);
    }

    #[test]
    fn test_cache_config_with_gcs_deserialization() {
        let yaml = r#"
local:
  enabled: false
remotes:
  gcs:
    bucket: "my-gcs-cache"
order: ["gcs"]
"#;
        let config: CacheConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(!config.local.enabled);

        let remotes = config.remotes.unwrap();
        assert!(remotes.enabled); // Should default to true
        let gcs_config = remotes.gcs.unwrap();
        assert_eq!(gcs_config.bucket, "my-gcs-cache");

        assert_eq!(config.order, vec!["gcs"]);
    }

    #[test]
    fn test_cache_config_with_disabled_remotes() {
        let yaml = r#"
local:
  enabled: true
remotes:
  enabled: false
  s3:
    bucket: "my-s3-cache"
    region: "us-west-2"
"#;
        let config: CacheConfig = serde_yaml::from_str(yaml).unwrap();

        assert!(config.local.enabled);

        let remotes = config.remotes.unwrap();
        assert!(!remotes.enabled); // Explicitly disabled
        let s3_config = remotes.s3.unwrap();
        assert_eq!(s3_config.bucket, "my-s3-cache");
    }

    #[test]
    fn test_update_config_default() {
        let config = UpdateConfig::default();
        assert!(config.enabled);
        assert_eq!(config.check_interval_days, 7);
        assert!(!config.prerelease);
    }

    #[test]
    fn test_update_config_deserialization() {
        let yaml = r#"
enabled: true
check_interval_days: 14
prerelease: true
"#;
        let config: UpdateConfig = serde_yaml::from_str(yaml).unwrap();
        assert!(config.enabled);
        assert_eq!(config.check_interval_days, 14);
        assert!(config.prerelease);
    }

    #[test]
    fn test_tool_config_default() {
        let config = ToolConfig::default();
        assert!(config.max_parallel > 0); // Should be calculated from available parallelism
        assert_eq!(config.reserved_threads, 1); // Default reserved threads
        assert!(!config.verbose);
        assert!(!config.fast_fail);
        assert!(config.min_version.is_none());

        // Check nested defaults
        assert!(config.cache.local.enabled);
        assert!(config.update.enabled);
    }

    /// A `bake.yml` without a `config` section and one whose `config` section
    /// omits a key must resolve to the same value for it.
    #[test]
    fn test_tool_config_default_matches_empty_config_section() {
        let from_default = ToolConfig::default();
        let from_empty: ToolConfig = serde_yaml::from_str("{}").unwrap();
        assert_eq!(from_default.fast_fail, from_empty.fast_fail);
        assert_eq!(from_default.verbose, from_empty.verbose);
        assert_eq!(from_default.reserved_threads, from_empty.reserved_threads);
    }

    #[test]
    fn test_tool_config_deserialization() {
        let yaml = r#"
maxParallel: 4
reservedThreads: 2
verbose: true
fastFail: false
minVersion: "1.0.0"
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.max_parallel, 4);
        assert_eq!(config.reserved_threads, 2);
        assert!(config.verbose);
        assert!(!config.fast_fail);
        assert_eq!(config.min_version, Some("1.0.0".to_string()));
    }

    #[test]
    fn test_complex_tool_config_deserialization() {
        let yaml = r#"
maxParallel: 8
verbose: true
fastFail: false
minVersion: "2.1.0"
cache:
  local:
    enabled: true
    path: "/opt/cache"
  remotes:
    s3:
      bucket: "build-cache"
      region: "us-east-1"
    gcs:
      bucket: "backup-cache"
  order: ["local", "s3", "gcs"]
update:
  enabled: true
  check_interval_days: 3
  prerelease: true
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();

        // Validate main config
        assert_eq!(config.max_parallel, 8);
        assert!(config.verbose);
        assert!(!config.fast_fail);
        assert_eq!(config.min_version, Some("2.1.0".to_string()));

        // Validate cache config
        assert!(config.cache.local.enabled);
        assert_eq!(config.cache.local.path, Some(PathBuf::from("/opt/cache")));

        let remotes = config.cache.remotes.as_ref().unwrap();
        let s3_config = remotes.s3.as_ref().unwrap();
        assert_eq!(s3_config.bucket, "build-cache");

        let gcs_config = remotes.gcs.as_ref().unwrap();
        assert_eq!(gcs_config.bucket, "backup-cache");

        assert_eq!(config.cache.order, vec!["local", "s3", "gcs"]);

        // Validate update config
        assert!(config.update.enabled);
        assert_eq!(config.update.check_interval_days, 3);
        assert!(config.update.prerelease);

        // Validate overall configuration
        assert!(config.validate().is_ok());
    }

    #[test]
    fn test_cache_order_validation() {
        let yaml = r#"
order: ["invalid_strategy"]
"#;
        let config: CacheConfig = serde_yaml::from_str(yaml).unwrap();
        let validation_result = config.validate();

        // This should fail because "invalid_strategy" is not a valid cache strategy
        assert!(validation_result.is_err());
    }

    #[test]
    fn test_valid_cache_order_validation() {
        let yaml = r#"
cache:
  order: ["local", "s3", "gcs"]
"#;
        let config: CacheConfig = serde_yaml::from_str(yaml).unwrap();
        let validation_result = config.validate();

        // This should pass because all strategies are valid
        assert!(validation_result.is_ok());
    }

    #[test]
    fn test_reserved_threads_zero() {
        // Test CI scenario where all threads should be used
        let yaml = r#"
reservedThreads: 0
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.reserved_threads, 0);

        // When only reserved_threads is specified, max_parallel uses the default (available threads)
        let expected_max = std::thread::available_parallelism().unwrap().get();
        assert_eq!(config.max_parallel, expected_max);

        // With reservedThreads: 0, effective should be all available threads
        assert_eq!(config.effective_max_parallel(), expected_max);
    }

    #[test]
    fn test_reserved_threads_calculation() {
        // Test that effective max_parallel calculation respects reserved_threads
        let available = std::thread::available_parallelism().unwrap().get();

        // Test with default reserved threads (1) - max_parallel defaults to available, effective is available-1
        let default_config = ToolConfig::default();
        assert_eq!(default_config.max_parallel, available);
        assert_eq!(
            default_config.effective_max_parallel(),
            available.saturating_sub(1).max(1)
        );

        // Test when both max_parallel and reserved_threads are explicitly set
        let yaml = format!(
            "maxParallel: {}\nreservedThreads: 2",
            available.saturating_sub(2)
        );
        let config: ToolConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(config.max_parallel, available.saturating_sub(2));
        assert_eq!(config.reserved_threads, 2);
    }

    #[test]
    fn test_reserved_threads_default_function() {
        assert_eq!(reserved_threads_default(), 1);
    }

    #[test]
    fn test_effective_max_parallel() {
        let available = std::thread::available_parallelism().unwrap().get();

        // Test with reserved_threads = 0 (CI scenario) - should equal available threads
        let yaml = r#"
reservedThreads: 0
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();
        // When reservedThreads is 0, we should get all available threads
        assert_eq!(config.effective_max_parallel(), available);

        // Test with reserved_threads = 2 - should take min of max_parallel and (available - 2)
        let yaml = r#"
reservedThreads: 2
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();
        let expected = std::cmp::min(config.max_parallel, available.saturating_sub(2)).max(1);
        assert_eq!(config.effective_max_parallel(), expected);

        // Test default behavior - should take min of default max_parallel and (available - 1)
        let default_config = ToolConfig::default();
        let expected =
            std::cmp::min(default_config.max_parallel, available.saturating_sub(1)).max(1);
        assert_eq!(default_config.effective_max_parallel(), expected);

        // Test with both maxParallel and reservedThreads explicitly set
        let yaml = r#"
maxParallel: 2
reservedThreads: 1
"#;
        let config: ToolConfig = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(config.max_parallel, 2);
        assert_eq!(config.reserved_threads, 1);
        // Should use maxParallel=2 since it's lower than (available-1)
        assert_eq!(config.effective_max_parallel(), 2);

        // Test where reserved_threads limits more than maxParallel
        let yaml = format!(
            "maxParallel: {}\nreservedThreads: {}",
            available, // Set max_parallel to available
            2          // Reserve 2 threads
        );
        let config: ToolConfig = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(config.max_parallel, available);
        assert_eq!(config.reserved_threads, 2);
        // Should use (available-2) since it's lower than maxParallel
        assert_eq!(config.effective_max_parallel(), available.saturating_sub(2));
    }

    #[test]
    fn test_effective_max_parallel_never_below_one() {
        let available = std::thread::available_parallelism().unwrap().get();
        let config = ToolConfig {
            reserved_threads: available + 5,
            ..ToolConfig::default()
        };
        assert_eq!(config.effective_max_parallel(), 1);

        let config = ToolConfig {
            max_parallel: 0,
            ..ToolConfig::default()
        };
        assert_eq!(config.effective_max_parallel(), 1);
    }

    #[test_case(None, 6; "unset keeps effective")]
    #[test_case(Some("2"), 2; "lower than effective")]
    #[test_case(Some("6"), 6; "equal to effective")]
    #[test_case(Some("8"), 6; "higher than effective")]
    fn test_process_capacity_bounds(bake_cpus: Option<&str>, expected: usize) {
        // Effective maxParallel is min(6, available) with no reserved threads, so it is 6
        // only on hosts with at least 6 cores; smaller hosts cannot exercise these cases.
        if std::thread::available_parallelism().unwrap().get() < 6 {
            return;
        }
        let config = ToolConfig {
            max_parallel: 6,
            reserved_threads: 0,
            ..ToolConfig::default()
        };
        assert_eq!(config.process_capacity(bake_cpus), Ok(expected));
    }

    #[test_case("0"; "zero")]
    #[test_case("-1"; "negative")]
    #[test_case("abc"; "letters")]
    #[test_case(""; "empty")]
    #[test_case("+4"; "plus sign")]
    #[test_case(" 4"; "leading space")]
    #[test_case("4.0"; "decimal")]
    fn test_process_capacity_rejects_invalid(bake_cpus: &str) {
        let err = ToolConfig::default()
            .process_capacity(Some(bake_cpus))
            .unwrap_err();
        assert!(err.contains("BAKE_CPUS"), "{err}");
        assert!(err.contains(&format!("{bake_cpus:?}")), "{err}");
    }

    /// A home directory holding `.bake/config.yaml` with `content`.
    fn home_with_settings(content: &str) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".bake")).unwrap();
        std::fs::write(home.path().join(".bake/config.yaml"), content).unwrap();
        home
    }

    fn slots(machine_limit: u32, overcommit_factor: f64) -> MachineSettings {
        MachineSettings::Slots {
            machine_limit,
            overcommit_factor,
        }
    }

    #[test_case(8, 7; "available minus one")]
    #[test_case(1, 1; "at least one")]
    fn test_machine_settings_default_without_file(available: usize, limit: u32) {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(
            MachineSettings::resolve(Some(home.path()), None, None, available),
            Ok(slots(limit, 1.5))
        );
        assert_eq!(
            MachineSettings::resolve(None, None, None, available),
            Ok(slots(limit, 1.5))
        );
    }

    #[test_case("machineLimit: 4", slots(4, 1.5); "limit set")]
    #[test_case("machineLimit: off", MachineSettings::NoSlots; "limit off")]
    #[test_case("overcommitFactor: 2", slots(7, 2.0); "integer factor without limit")]
    #[test_case("overcommitFactor: 1.25\nmachineLimit: 3", slots(3, 1.25); "both set")]
    #[test_case("", slots(7, 1.5); "empty file")]
    #[test_case("# nothing here\n", slots(7, 1.5); "comments only")]
    #[test_case("machineLimit: ~", slots(7, 1.5); "null limit")]
    fn test_machine_settings_from_file(content: &str, expected: MachineSettings) {
        let home = home_with_settings(content);
        assert_eq!(
            MachineSettings::resolve(Some(home.path()), None, None, 8),
            Ok(expected)
        );
    }

    #[test_case("machineLimit: [4", "config.yaml"; "unparsable")]
    #[test_case("machinelimit: 4", "machinelimit"; "unknown key")]
    fn test_machine_settings_rejects_malformed_file(content: &str, named: &str) {
        let home = home_with_settings(content);
        let err = MachineSettings::resolve(Some(home.path()), None, None, 8).unwrap_err();
        assert!(err.contains(named), "{err}");
        assert!(err.contains("config.yaml"), "{err}");
    }

    #[test_case("machineLimit: 0", "machineLimit"; "limit zero")]
    #[test_case("machineLimit: -1", "-1"; "limit negative")]
    #[test_case("machineLimit: 4.0", "4.0"; "limit not an integer")]
    #[test_case("machineLimit: Off", "Off"; "limit off capitalised")]
    #[test_case("machineLimit: OFF", "OFF"; "limit off upper case")]
    #[test_case("machineLimit: \"4\"", "machineLimit"; "limit quoted number")]
    #[test_case("machineLimit: 4294967296", "4294967296"; "limit too large")]
    #[test_case("overcommitFactor: 0.5", "0.5"; "factor below one")]
    #[test_case("overcommitFactor: .nan", "overcommitFactor"; "factor nan")]
    #[test_case("overcommitFactor: .inf", "overcommitFactor"; "factor infinite")]
    #[test_case("overcommitFactor: high", "high"; "factor not a number")]
    #[test_case("machineLimit: off\novercommitFactor: 0.5", "overcommitFactor"; "off with invalid factor")]
    fn test_machine_settings_rejects_invalid_file(content: &str, named: &str) {
        let home = home_with_settings(content);
        let err = MachineSettings::resolve(Some(home.path()), None, None, 8).unwrap_err();
        assert!(err.contains(named), "{err}");
        assert!(err.contains("config.yaml"), "{err}");
        assert!(err.contains("line"), "{err}");
    }

    #[test]
    fn test_machine_settings_rejects_directory_at_settings_path() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".bake/config.yaml")).unwrap();
        let err = MachineSettings::resolve(Some(home.path()), None, None, 8).unwrap_err();
        assert!(err.contains("config.yaml"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn test_machine_settings_rejects_unreadable_file() {
        use std::os::unix::fs::PermissionsExt;
        let home = home_with_settings("machineLimit: 4");
        let path = home.path().join(".bake/config.yaml");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        // Root reads the file regardless of its mode, so there is nothing to refuse.
        if std::fs::read_to_string(&path).is_ok() {
            return;
        }
        let err = MachineSettings::resolve(Some(home.path()), None, None, 8).unwrap_err();
        assert!(err.contains("config.yaml"), "{err}");
    }

    #[test]
    fn test_machine_settings_opt_out_skips_broken_file() {
        let home = home_with_settings("machineLimit: [4");
        assert_eq!(
            MachineSettings::resolve(Some(home.path()), Some("1"), None, 8),
            Ok(MachineSettings::NoSlots)
        );
    }

    #[test]
    fn test_machine_settings_empty_opt_out_is_ignored() {
        let home = home_with_settings("machineLimit: 4");
        assert_eq!(
            MachineSettings::resolve(Some(home.path()), Some(""), None, 8),
            Ok(slots(4, 1.5))
        );
    }

    #[test_case("machineLimit: 4", None; "without opt-out")]
    #[test_case("machineLimit: 4", Some("1"); "with opt-out")]
    #[test_case("machineLimit: [4", None; "broken file is not read")]
    fn test_machine_settings_inherited_bake_cpus_takes_no_slots(
        content: &str,
        opt_out: Option<&str>,
    ) {
        let home = home_with_settings(content);
        assert_eq!(
            MachineSettings::resolve(Some(home.path()), opt_out, Some("2"), 8),
            Ok(MachineSettings::NoSlots)
        );
    }

    #[test_case(None; "without opt-out")]
    #[test_case(Some("1"); "with opt-out")]
    fn test_machine_settings_rejects_invalid_inherited_bake_cpus(opt_out: Option<&str>) {
        let err = MachineSettings::resolve(None, opt_out, Some("0"), 8).unwrap_err();
        assert!(err.contains("BAKE_CPUS"), "{err}");
    }
}
