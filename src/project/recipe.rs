use std::{
    collections::BTreeMap,
    io::Read,
    path::{Path, PathBuf},
};

use anyhow::bail;
use globset::{GlobBuilder, GlobSetBuilder};
use ignore::WalkBuilder;
use indexmap::IndexMap;
use log::{debug, warn};
use pathdiff::diff_paths;
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialOrd, Ord, Deserialize, Clone, PartialEq, Eq, Hash, Default)]
pub enum Status {
    Done,
    Error,
    #[default]
    Idle,
    Running,
}

#[derive(Debug, PartialOrd, Ord, Deserialize, Clone, PartialEq, Eq, Hash, Default)]
pub struct RunStatus {
    pub status: Status,
    pub output: String,
}

#[derive(Debug, PartialOrd, Ord, Deserialize, Serialize, Clone, PartialEq, Eq, Hash, Default)]
pub struct RecipeCacheConfig {
    #[serde(default)]
    pub inputs: Vec<String>,

    #[serde(default)]
    pub outputs: Vec<String>,
}

#[derive(Debug, Deserialize, Serialize, Clone, PartialEq, Eq, Default)]
pub struct Recipe {
    #[serde(skip)]
    pub name: String,

    #[serde(skip)]
    pub cookbook: String,

    #[serde(skip)]
    pub config_path: PathBuf,

    #[serde(skip)]
    pub project_root: PathBuf,

    #[serde(default)]
    pub cache: Option<RecipeCacheConfig>,

    pub description: Option<String>,

    /// Tags for filtering recipes (e.g., "frontend", "backend", "api")
    #[serde(default)]
    pub tags: Vec<String>,

    /// Recipe-level variables
    #[serde(default)]
    pub variables: IndexMap<String, serde_yaml::Value>,

    /// Environment-specific variable overrides for this recipe
    #[serde(default)]
    pub overrides: BTreeMap<String, IndexMap<String, serde_yaml::Value>>,

    /// Processed variables for runtime use (combines variables + overrides)
    #[serde(skip)]
    pub processed_variables: IndexMap<String, serde_yaml::Value>,

    #[serde(default)]
    pub environment: Vec<String>,

    /// CPU request, kept as the raw YAML value so a malformed request fails only
    /// runs whose execution plan includes this recipe. Parse with [`CpuRequest::parse`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpus: Option<serde_yaml::Value>,

    pub dependencies: Option<Vec<String>>,
    #[serde(default)]
    pub run: String,

    /// Template to use for this recipe (alternative to inline definition)
    pub template: Option<String>,

    /// Parameters to pass to the template
    #[serde(default)]
    pub parameters: std::collections::BTreeMap<String, serde_yaml::Value>,

    #[serde(skip)]
    pub run_status: RunStatus,
}

/// Environment variable bake sets to a recipe's CPU grant. It never enters a cache key.
pub const BAKE_CPUS_ENV: &str = "BAKE_CPUS";

/// A recipe's CPU request: the CPUs it needs to start (`floor`) and the most it can use
/// (`ceiling`). `ceiling` is `None` when the recipe declared only `min`, leaving the
/// ceiling to be supplied by [`CpuRequest::with_ceiling`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CpuRequest {
    pub floor: usize,
    pub ceiling: Option<usize>,
}

impl CpuRequest {
    /// Parses a recipe's raw `cpus` value.
    ///
    /// Accepted: absent or null (1..1), an integer `n >= 1` (n..n), or a map with keys
    /// `min` and/or `max`, each an integer >= 1, with `min <= max` when both are given.
    /// The error names the offending value.
    pub fn parse(raw: Option<&serde_yaml::Value>) -> Result<Self, String> {
        use serde_yaml::Value;
        match raw {
            None | Some(Value::Null) => Ok(Self {
                floor: 1,
                ceiling: Some(1),
            }),
            Some(value @ Value::Number(_)) => {
                let n = positive_int(value).ok_or_else(|| {
                    format!("{} is not a whole number of at least 1", render(value))
                })?;
                Ok(Self {
                    floor: n,
                    ceiling: Some(n),
                })
            }
            Some(Value::Mapping(map)) if !map.is_empty() => {
                let (mut min, mut max) = (None, None);
                for (key, value) in map {
                    let slot = match key.as_str() {
                        Some("min") => &mut min,
                        Some("max") => &mut max,
                        _ => {
                            return Err(format!(
                                "unknown key {} (expected min and/or max)",
                                render(key)
                            ));
                        }
                    };
                    *slot = Some(positive_int(value).ok_or_else(|| {
                        format!(
                            "{} {} is not a whole number of at least 1",
                            render(key),
                            render(value)
                        )
                    })?);
                }
                if let (Some(min), Some(max)) = (min, max)
                    && min > max
                {
                    return Err(format!("min {min} is above max {max}"));
                }
                Ok(Self {
                    floor: min.unwrap_or(1),
                    ceiling: max,
                })
            }
            Some(value) => Err(format!(
                "{} must be a whole number of at least 1 or a map with min and/or max",
                render(value)
            )),
        }
    }

    /// Supplies `cap` as the ceiling when the recipe left it out. The floor is not
    /// lowered, so it may exceed the ceiling until [`CpuRequest::clamped`] is applied.
    pub fn with_ceiling(self, cap: usize) -> Self {
        Self {
            ceiling: Some(self.ceiling.unwrap_or(cap)),
            ..self
        }
    }

    /// Lowers the floor and any declared ceiling to at most `cap`.
    pub fn clamped(self, cap: usize) -> Self {
        Self {
            floor: self.floor.min(cap),
            ceiling: self.ceiling.map(|c| c.min(cap)),
        }
    }
}

/// Returns the value as a `usize` when it is a YAML integer of at least 1.
fn positive_int(value: &serde_yaml::Value) -> Option<usize> {
    value
        .as_u64()
        .filter(|n| *n >= 1)
        .and_then(|n| usize::try_from(n).ok())
}

/// Renders a YAML value on one line for error messages.
fn render(value: &serde_yaml::Value) -> String {
    serde_yaml::to_string(value)
        .map(|s| s.trim().replace('\n', " "))
        .unwrap_or_else(|_| format!("{value:?}"))
}

#[derive(Serialize, Debug)]
struct RecipeHashData {
    environment: BTreeMap<String, String>,
    file_hashes: BTreeMap<PathBuf, String>,
    run: String,
    tags: Vec<String>,
    variables: BTreeMap<String, String>,
}

impl Recipe {
    pub fn full_name(&self) -> String {
        format!("{}:{}", self.cookbook, self.name)
    }

    /// Gets the hash of the recipe's intrinsic properties (command, vars, env, inputs).
    pub fn get_self_hash(&self) -> anyhow::Result<String> {
        debug!("Getting hash for recipe: {}", self.name);
        let cookbook_dir = self
            .config_path
            .parent()
            .unwrap()
            .canonicalize()
            .unwrap_or_else(|_| self.config_path.parent().unwrap().to_path_buf());
        let mut file_hashes = BTreeMap::<PathBuf, String>::new();

        if let Some(cache) = &self.cache
            && !cache.inputs.is_empty()
        {
            // A named file is read directly: walking its directory to find it would visit every
            // file beside it, which at a project root is the whole tree.
            let (named, globs): (Vec<String>, Vec<String>) = cache
                .inputs
                .iter()
                .cloned()
                .partition(|input| !is_glob(unquote(input)));
            for input in &named {
                self.hash_named_file(unquote(input), &cookbook_dir, &mut file_hashes);
            }

            // Group patterns by their walk roots (performance optimization)
            let pattern_groups = self.group_patterns_by_walk_root(&globs, &cookbook_dir)?;

            // Process each group with simplified canonical path logic
            for (walk_root, patterns) in pattern_groups {
                debug!("Walking from {walk_root:?} for patterns: {patterns:?}");
                self.walk_and_hash(&walk_root, &patterns, &cookbook_dir, &mut file_hashes)?;
            }
        }

        // Add environment variables. BAKE_CPUS carries the run's CPU grant, which must
        // not change the cache key.
        let environment = self
            .environment
            .iter()
            .filter(|env| env.as_str() != BAKE_CPUS_ENV)
            .map(|env| (env.clone(), std::env::var(env).unwrap_or_default()))
            .collect::<BTreeMap<String, String>>();

        // We need to sort the hashes so that the hash is always the same independently of the order which they are declared
        // Convert YAML variables to strings for hashing
        let variables: BTreeMap<String, String> = self
            .variables
            .iter()
            .map(|(k, v)| {
                let string_value = match v {
                    serde_yaml::Value::String(s) => s.clone(),
                    _ => serde_yaml::to_string(v)
                        .unwrap_or_else(|_| "null".to_string())
                        .trim()
                        .to_string(),
                };
                (k.clone(), string_value)
            })
            .collect();

        // Create hash data structure and hash it
        let hash_data = RecipeHashData {
            file_hashes,
            environment,
            variables,
            tags: self.tags.clone(),
            run: self.run.clone(),
        };

        debug!("Hash data: {hash_data:?}");

        let mut hasher = blake3::Hasher::new();
        hasher.update(serde_json::to_string(&hash_data).unwrap().as_bytes());
        let hash = hasher.finalize();
        Ok(hash.to_string())
    }

    /// Walks files and hashes them using simplified canonical path logic.
    fn walk_and_hash(
        &self,
        walk_root: &Path,
        patterns: &[String],
        cookbook_dir: &Path,
        file_hashes: &mut BTreeMap<PathBuf, String>,
    ) -> anyhow::Result<()> {
        // Every path the walk yields is matched as it comes, so the root must be canonical; a
        // root that cannot be resolved has nothing to walk.
        let Ok(walk_root) = walk_root.canonicalize() else {
            return Ok(());
        };
        let walk_root = walk_root.as_path();

        // Convert patterns to canonical absolute patterns for matching
        let canonical_patterns = self.resolve_patterns_to_canonical(patterns, cookbook_dir)?;

        // Build globset for matching
        let mut globset_builder = GlobSetBuilder::new();
        for pattern in &canonical_patterns {
            debug!("Adding canonical pattern: {pattern:?}");
            let pattern_str = pattern.to_string_lossy();
            match GlobBuilder::new(&pattern_str)
                .literal_separator(true)
                .build()
            {
                Ok(glob) => globset_builder.add(glob),
                Err(err) => {
                    bail!(
                        "Recipe Hash ('{}'): Failed to build glob for canonical pattern '{}': {:?}",
                        self.full_name(),
                        pattern_str,
                        err
                    );
                }
            };
        }

        let globset = globset_builder.build().map_err(|err| {
            anyhow::anyhow!(
                "Recipe Hash ('{}'): Failed to build glob set: {:?}",
                self.full_name(),
                err
            )
        })?;

        // Walk files from the root. Hidden files count as inputs, but git's own metadata (a
        // repository's `.git` directory, or a linked worktree's `.git` file) never does, and a
        // repository's `.git` directory can hold far more files than the tree it tracks.
        let mut walk_builder = WalkBuilder::new(walk_root);
        let walker = walk_builder
            .hidden(false)
            .filter_entry(|entry| entry.file_name() != ".git")
            .build();

        for result in walker {
            match result {
                Ok(entry) => {
                    if !entry
                        .file_type()
                        .is_some_and(|file_type| file_type.is_file())
                    {
                        continue;
                    }
                    // The walk root is canonical and the walk follows no symbolic links, so
                    // every path it yields is canonical already.
                    let canonical_file = entry.path();
                    if globset.is_match(canonical_file) {
                        hash_file(canonical_file, cookbook_dir, file_hashes);
                    }
                }
                Err(err) => {
                    warn!("Error reading file during walk: {err:?}");
                }
            }
        }

        Ok(())
    }

    /// Hashes the file an input names without a glob, resolved against the cookbook directory.
    /// A path that does not exist, is not a file, or is itself a symbolic link adds nothing, as
    /// the walk for a glob yields no symbolic links.
    fn hash_named_file(
        &self,
        input: &str,
        cookbook_dir: &Path,
        file_hashes: &mut BTreeMap<PathBuf, String>,
    ) {
        let path = cookbook_dir.join(input);
        let is_link = path
            .symlink_metadata()
            .is_ok_and(|metadata| metadata.file_type().is_symlink());
        if is_link {
            return;
        }
        let Ok(canonical_file) = path.canonicalize() else {
            return;
        };
        if canonical_file.is_file() {
            hash_file(&canonical_file, cookbook_dir, file_hashes);
        }
    }

    /// Converts input patterns to canonical absolute patterns for consistent matching.
    fn resolve_patterns_to_canonical(
        &self,
        patterns: &[String],
        cookbook_dir: &Path,
    ) -> anyhow::Result<Vec<PathBuf>> {
        let mut canonical_patterns = Vec::new();

        for pattern in patterns {
            let pattern_path = PathBuf::from(unquote(pattern));
            let resolved_pattern = if pattern_path.is_absolute() {
                pattern_path
            } else {
                cookbook_dir.join(&pattern_path)
            };

            // For glob patterns, we need to resolve the non-glob part
            let canonical_pattern = if pattern.contains('*') || pattern.contains('?') {
                // Find the first glob character
                let pattern_str = resolved_pattern.to_string_lossy();
                if let Some(glob_pos) = pattern_str.find(['*', '?']) {
                    // Split at the last directory separator before the glob
                    let pre_glob = &pattern_str[..glob_pos];
                    if let Some(dir_pos) = pre_glob.rfind('/') {
                        let dir_part = &pattern_str[..dir_pos];
                        let glob_part = &pattern_str[dir_pos..];

                        // Canonicalize the directory part, keep the glob part
                        let canonical_dir = PathBuf::from(dir_part)
                            .canonicalize()
                            .unwrap_or_else(|_| PathBuf::from(dir_part));
                        PathBuf::from(format!("{}{}", canonical_dir.to_string_lossy(), glob_part))
                    } else {
                        resolved_pattern
                    }
                } else {
                    resolved_pattern
                }
            } else {
                // Non-glob pattern, canonicalize if it exists
                resolved_pattern.canonicalize().unwrap_or(resolved_pattern)
            };

            canonical_patterns.push(canonical_pattern);
        }

        Ok(canonical_patterns)
    }

    /// Groups input patterns by their optimal walk root directories.
    /// This allows us to run separate walks for patterns with different roots.
    fn group_patterns_by_walk_root(
        &self,
        inputs: &[String],
        cookbook_dir: &Path,
    ) -> anyhow::Result<Vec<(PathBuf, Vec<String>)>> {
        use std::collections::HashMap;

        let mut groups: HashMap<PathBuf, Vec<String>> = HashMap::new();

        for input in inputs {
            let walk_root = self.find_walk_root_for_pattern(input, cookbook_dir);
            groups.entry(walk_root).or_default().push(input.clone());
        }

        Ok(groups.into_iter().collect())
    }

    /// Finds the optimal walk root for a given pattern.
    fn find_walk_root_for_pattern(&self, pattern: &str, cookbook_dir: &Path) -> PathBuf {
        let pattern_path = PathBuf::from(pattern);

        let resolved = if pattern_path.is_absolute() {
            pattern_path
        } else {
            cookbook_dir.join(&pattern_path)
        };

        // Find the first existing parent directory for optimal walking
        let mut current = resolved.as_path();
        while let Some(parent) = current.parent() {
            if parent.exists() {
                return parent
                    .canonicalize()
                    .unwrap_or_else(|_| parent.to_path_buf());
            }
            current = parent;
        }

        // Fallback to cookbook directory
        cookbook_dir
            .canonicalize()
            .unwrap_or_else(|_| cookbook_dir.to_path_buf())
    }
}

/// Strips the quotes, single or double, that YAML serialization can leave around an input,
/// especially one a helper returns.
fn unquote(input: &str) -> &str {
    let trimmed = input.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('\'') && trimmed.ends_with('\''))
            || (trimmed.starts_with('"') && trimmed.ends_with('"')))
    {
        &trimmed[1..trimmed.len() - 1]
    } else {
        trimmed
    }
}

/// Whether an input holds glob syntax, as opposed to naming one path.
fn is_glob(input: &str) -> bool {
    input.contains(['*', '?', '[', ']', '{', '}', '\\'])
}

/// Hashes the file at `canonical_file` into `file_hashes`, keyed by its path relative to
/// `cookbook_dir` so the key does not depend on where the project is checked out.
fn hash_file(
    canonical_file: &Path,
    cookbook_dir: &Path,
    file_hashes: &mut BTreeMap<PathBuf, String>,
) {
    let relative_key = if let Ok(rel) = canonical_file.strip_prefix(cookbook_dir) {
        rel.to_path_buf()
    } else if let Some(rel) = diff_paths(canonical_file, cookbook_dir) {
        rel
    } else {
        canonical_file.to_path_buf()
    };

    debug!("Hashing file: {canonical_file:?} (key: {relative_key:?})");

    let mut buf = Vec::new();
    let read = std::fs::File::open(canonical_file).and_then(|mut file| file.read_to_end(&mut buf));
    if let Err(err) = read {
        warn!("Error reading file {canonical_file:?}: {err}");
        return;
    }
    file_hashes.insert(relative_key, blake3::hash(&buf).to_string());
}

#[cfg(test)]
mod tests {

    use std::collections::HashSet;

    use test_case::test_case;

    use super::*;

    fn config_path(path_str: &str) -> String {
        env!("CARGO_MANIFEST_DIR").to_owned() + "/resources/tests" + path_str
    }

    #[test]
    fn test_hash() {
        let mut recipe = Recipe {
            name: String::from("test"),
            cookbook: String::from("test"),
            project_root: PathBuf::from(config_path("/valid/")),
            config_path: PathBuf::from(config_path("/valid/foo/cookbook.yml")),
            description: None,
            tags: vec![],
            dependencies: None,
            environment: vec!["FOO".to_owned()],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            run: String::from("test"),
            cache: Some(RecipeCacheConfig {
                inputs: vec![String::from("build.sh"), String::from("../*.txt")],
                ..Default::default()
            }),
            template: None,
            parameters: std::collections::BTreeMap::new(),
            run_status: RunStatus::default(),
            cpus: None,
        };
        // SAFETY: Test code - environment variable used only in this test
        unsafe { std::env::set_var("FOO", "bar") };
        let hash1 = recipe.get_self_hash().unwrap();

        recipe.run = "test2".to_owned();
        let hash2 = recipe.get_self_hash().unwrap();
        assert_ne!(hash1, hash2);

        recipe.cache.as_mut().unwrap().inputs.pop();
        let hash3 = recipe.get_self_hash().unwrap();

        recipe.cache.as_mut().unwrap().inputs.pop();
        let hash4 = recipe.get_self_hash().unwrap();

        recipe.variables = IndexMap::from([(
            "FOO".to_owned(),
            serde_yaml::Value::String("bar".to_owned()),
        )]);
        let hash5 = recipe.get_self_hash().unwrap();

        // SAFETY: Test code - environment variable used only in this test
        unsafe { std::env::set_var("FOO", "not_bar") };
        let hash6 = recipe.get_self_hash().unwrap();

        // All hashes should be unique
        let mut set = HashSet::new();
        assert!(set.insert(hash1));
        assert!(set.insert(hash2));
        assert!(set.insert(hash3));
        assert!(set.insert(hash4));
        assert!(set.insert(hash5));
        assert!(set.insert(hash6));
    }

    #[test]
    fn test_cache_inputs_with_quotes() {
        // Test that cache inputs handle quoted glob patterns correctly by stripping quotes
        // when resolving patterns for glob matching

        let yaml_normal = r#"
inputs:
  - "**/*.rs"
  - "normal/**/*.txt"
"#;

        let cache_normal: RecipeCacheConfig = serde_yaml::from_str(yaml_normal).unwrap();

        // Verify normal parsing
        assert_eq!(cache_normal.inputs.len(), 2);
        assert_eq!(cache_normal.inputs[0], "**/*.rs");
        assert_eq!(cache_normal.inputs[1], "normal/**/*.txt");

        // Test that YAML's triple-quote syntax (which it uses when re-serializing strings with quotes)
        // parses to the string WITH quotes, but glob matching should strip them
        let yaml_triple = r#"
inputs:
  - '''**/*.rs'''
  - '"src/**/*.txt"'
"#;
        let cache_triple: RecipeCacheConfig = serde_yaml::from_str(yaml_triple).unwrap();

        // YAML parses these WITH quotes (as literal characters in the string)
        assert_eq!(cache_triple.inputs[0], "'**/*.rs'");
        assert_eq!(cache_triple.inputs[1], "\"src/**/*.txt\"");

        // But when used for glob matching, resolve_patterns_to_canonical will strip the quotes
        // so both '**/*.rs' and **/*.rs will work as the same glob pattern
    }

    #[test]
    fn test_relative_glob_matching() {
        // Create a recipe with relative patterns to test glob matching
        let recipe = Recipe {
            name: String::from("test"),
            cookbook: String::from("test"),
            project_root: PathBuf::from(config_path("/valid/")),
            config_path: PathBuf::from(config_path("/valid/foo/cookbook.yml")),
            description: None,
            tags: vec![],
            dependencies: None,
            environment: vec![],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            run: String::from("test"),
            cache: Some(RecipeCacheConfig {
                inputs: vec![
                    String::from("build.sh"), // should match foo/build.sh
                    String::from("../*.txt"), // should match valid/dependency.txt and foo/not_a_dependency.txt
                ],
                ..Default::default()
            }),
            template: None,
            parameters: std::collections::BTreeMap::new(),
            run_status: RunStatus::default(),
            cpus: None,
        };

        // This should not panic and should find the files
        let result = recipe.get_self_hash();
        assert!(
            result.is_ok(),
            "Hash calculation should succeed: {result:?}"
        );

        // The hash should be reproducible
        let hash1 = recipe.get_self_hash().unwrap();
        let hash2 = recipe.get_self_hash().unwrap();
        assert_eq!(hash1, hash2, "Hash should be reproducible");
    }

    #[test]
    fn test_complex_relative_path_matching() {
        // Test the complex multi-level relative path pattern like quasar project
        let recipe = Recipe {
            name: String::from("complex-build"),
            cookbook: String::from("complex-paths"),
            project_root: PathBuf::from(config_path("/valid/")),
            config_path: PathBuf::from(config_path("/valid/nested/apps/gateway/cmd/cookbook.yml")),
            description: None,
            tags: vec![],
            dependencies: None,
            environment: vec![],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            run: String::from("echo 'test'"),
            cache: Some(RecipeCacheConfig {
                inputs: vec![
                    String::from("main.go"),                                 // simple relative
                    String::from("../../../../../libs/test_reader/**/*.go"), // complex multi-level pattern
                    String::from("../../shared.txt"),                        // intermediate level
                ],
                ..Default::default()
            }),
            template: None,
            parameters: std::collections::BTreeMap::new(),
            run_status: RunStatus::default(),
            cpus: None,
        };

        // This should not panic and should find the files including the complex path
        let result = recipe.get_self_hash();
        assert!(
            result.is_ok(),
            "Complex path hash calculation should succeed: {result:?}"
        );

        // The hash should be reproducible
        let hash1 = recipe.get_self_hash().unwrap();
        let hash2 = recipe.get_self_hash().unwrap();
        assert_eq!(hash1, hash2, "Complex path hash should be reproducible");
    }

    /// A recipe of a cookbook at `dir` whose cache inputs are `inputs`.
    fn recipe_with_inputs(dir: &Path, inputs: &[&str]) -> Recipe {
        Recipe {
            name: String::from("build"),
            cookbook: String::from("app"),
            project_root: dir.to_path_buf(),
            config_path: dir.join("cookbook.yml"),
            description: None,
            tags: vec![],
            dependencies: None,
            environment: vec![],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            run: String::from("true"),
            cache: Some(RecipeCacheConfig {
                inputs: inputs.iter().map(|input| input.to_string()).collect(),
                ..Default::default()
            }),
            template: None,
            parameters: BTreeMap::new(),
            run_status: RunStatus::default(),
            cpus: None,
        }
    }

    fn write(path: &Path, content: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }

    #[test_case(".git/objects/ab/cdef" ; "a repository's git directory")]
    #[test_case(".git" ; "a linked worktree's git file")]
    fn test_git_metadata_never_changes_the_hash(git_path: &str) {
        let dir = tempfile::TempDir::new().unwrap();
        write(&dir.path().join(git_path), "one");
        write(&dir.path().join("src/main.go"), "package main");
        let recipe = recipe_with_inputs(dir.path(), &["**/*"]);
        let before = recipe.get_self_hash().unwrap();

        write(&dir.path().join(git_path), "two");

        assert_eq!(recipe.get_self_hash().unwrap(), before);
    }

    #[test]
    fn test_other_hidden_directories_still_change_the_hash() {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        write(&dir.path().join(".config/settings.toml"), "one");
        let recipe = recipe_with_inputs(dir.path(), &["**/*"]);
        let before = recipe.get_self_hash().unwrap();

        write(&dir.path().join(".config/settings.toml"), "two");

        assert_ne!(recipe.get_self_hash().unwrap(), before);
    }

    #[test_case("gen.txt" ; "relative")]
    #[test_case("ABSOLUTE/gen.txt" ; "absolute")]
    fn test_a_named_input_file_is_hashed_even_when_gitignored(input: &str) {
        let dir = tempfile::TempDir::new().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        write(&dir.path().join(".gitignore"), "gen.txt\n");
        write(&dir.path().join("gen.txt"), "one");
        let input = input.replace("ABSOLUTE", &dir.path().to_string_lossy());
        let recipe = recipe_with_inputs(dir.path(), &[&input]);
        let before = recipe.get_self_hash().unwrap();

        write(&dir.path().join("gen.txt"), "two");

        assert_ne!(recipe.get_self_hash().unwrap(), before);
    }

    #[test]
    fn test_a_named_input_hashes_the_same_as_a_glob_matching_it() {
        let dir = tempfile::TempDir::new().unwrap();
        write(&dir.path().join("go.mod"), "module app");
        let named = recipe_with_inputs(dir.path(), &["go.mod"]);
        let globbed = recipe_with_inputs(dir.path(), &["go.mo?"]);

        assert_eq!(
            named.get_self_hash().unwrap(),
            globbed.get_self_hash().unwrap()
        );
    }

    #[test_case("missing.txt" ; "a missing file")]
    #[test_case("src" ; "a directory")]
    fn test_a_named_input_that_is_not_a_file_adds_nothing(input: &str) {
        let dir = tempfile::TempDir::new().unwrap();
        write(&dir.path().join("src/main.go"), "package main");
        let none = recipe_with_inputs(dir.path(), &[]);
        let named = recipe_with_inputs(dir.path(), &[input]);

        // A recipe whose inputs match nothing hashes like one with a cache and no inputs.
        let mut empty = none.clone();
        empty.cache.as_mut().unwrap().inputs = vec![];
        assert_eq!(
            named.get_self_hash().unwrap(),
            empty.get_self_hash().unwrap()
        );
    }

    #[cfg(unix)]
    #[test_case("link.txt" ; "named")]
    #[test_case("*.txt" ; "globbed")]
    fn test_a_symbolic_link_input_adds_nothing(input: &str) {
        let dir = tempfile::TempDir::new().unwrap();
        write(&dir.path().join("shared/data.txt"), "one");
        std::fs::create_dir_all(dir.path().join("app")).unwrap();
        std::os::unix::fs::symlink("../shared/data.txt", dir.path().join("app/link.txt")).unwrap();
        let recipe = recipe_with_inputs(&dir.path().join("app"), &[input]);
        let before = recipe.get_self_hash().unwrap();

        write(&dir.path().join("shared/data.txt"), "two");

        assert_eq!(recipe.get_self_hash().unwrap(), before);
    }

    #[test]
    fn test_tags_default_empty() {
        // Test that tags default to empty vector
        let recipe = Recipe::default();
        assert_eq!(recipe.tags, Vec::<String>::new());
    }

    #[test]
    fn test_tags_serialization() {
        // Test that tags serialize and deserialize correctly
        let yaml = r#"
name: test
description: "Test recipe"
tags: ["frontend", "build"]
run: echo "test"
"#;
        let recipe: Recipe = serde_yaml::from_str(yaml).unwrap();
        assert_eq!(recipe.tags, vec!["frontend", "build"]);
    }

    #[test]
    fn test_tags_affect_hash() {
        // Test that tags affect the recipe hash
        let mut recipe1 = Recipe {
            name: String::from("test"),
            cookbook: String::from("test"),
            project_root: PathBuf::from(config_path("/valid/")),
            config_path: PathBuf::from(config_path("/valid/foo/cookbook.yml")),
            description: None,
            tags: vec!["frontend".to_string()],
            dependencies: None,
            environment: vec![],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            run: String::from("test"),
            cache: None,
            template: None,
            parameters: std::collections::BTreeMap::new(),
            run_status: RunStatus::default(),
            cpus: None,
        };

        let hash1 = recipe1.get_self_hash().unwrap();

        // Change tags
        recipe1.tags = vec!["backend".to_string()];
        let hash2 = recipe1.get_self_hash().unwrap();

        assert_ne!(
            hash1, hash2,
            "Different tags should produce different hashes"
        );
    }

    fn parse_cpus(yaml: &str) -> Result<CpuRequest, String> {
        let raw: Option<serde_yaml::Value> = serde_yaml::from_str(yaml).unwrap();
        CpuRequest::parse(raw.as_ref())
    }

    #[test_case("~", 1, Some(1); "absent")]
    #[test_case("4", 4, Some(4); "plain number")]
    #[test_case("{min: 2, max: 6}", 2, Some(6); "min and max")]
    #[test_case("{min: 3, max: 3}", 3, Some(3); "min equal to max")]
    #[test_case("{min: 2}", 2, None; "min only leaves ceiling open")]
    #[test_case("{max: 6}", 1, Some(6); "max only floors at one")]
    fn test_cpu_request_accepted(yaml: &str, floor: usize, ceiling: Option<usize>) {
        assert_eq!(parse_cpus(yaml), Ok(CpuRequest { floor, ceiling }));
    }

    #[test]
    fn test_cpu_request_missing_field_is_one() {
        assert_eq!(
            CpuRequest::parse(None),
            Ok(CpuRequest {
                floor: 1,
                ceiling: Some(1)
            })
        );
    }

    #[test_case("0", "0"; "zero")]
    #[test_case("-2", "-2"; "negative")]
    #[test_case("4.0", "4.0"; "float")]
    #[test_case("1.5", "1.5"; "fraction")]
    #[test_case("'4'", "'4'"; "string")]
    #[test_case("[1, 2]", "1"; "sequence")]
    #[test_case("{}", "{}"; "empty map")]
    #[test_case("{min: 0}", "min 0"; "zero min")]
    #[test_case("{max: -1}", "max -1"; "negative max")]
    #[test_case("{min: 2.5}", "min 2.5"; "float min")]
    #[test_case("{min: 6, max: 4}", "min 6 is above max 4"; "min above max")]
    #[test_case("{min: 2, cores: 4}", "cores"; "unknown key")]
    fn test_cpu_request_refused(yaml: &str, named: &str) {
        let err = parse_cpus(yaml).unwrap_err();
        assert!(err.contains(named), "error {err:?} should name {named:?}");
    }

    #[test_case("{min: 2}", 8, 2, 8; "min only takes the cap")]
    #[test_case("{min: 2, max: 6}", 8, 2, 6; "declared ceiling kept")]
    fn test_cpu_request_with_ceiling(yaml: &str, cap: usize, floor: usize, ceiling: usize) {
        assert_eq!(
            parse_cpus(yaml).unwrap().with_ceiling(cap),
            CpuRequest {
                floor,
                ceiling: Some(ceiling)
            }
        );
    }

    #[test_case("6", 4, 4, Some(4); "plain number lowered")]
    #[test_case("{min: 2, max: 6}", 4, 2, Some(4); "ceiling lowered")]
    #[test_case("{min: 2, max: 3}", 4, 2, Some(3); "below cap untouched")]
    #[test_case("{min: 12}", 7, 7, None; "open ceiling stays open")]
    fn test_cpu_request_clamped(yaml: &str, cap: usize, floor: usize, ceiling: Option<usize>) {
        assert_eq!(
            parse_cpus(yaml).unwrap().clamped(cap),
            CpuRequest { floor, ceiling }
        );
    }

    #[test]
    fn test_bake_cpus_excluded_from_hash() {
        let recipe = Recipe {
            name: String::from("test"),
            cookbook: String::from("test"),
            config_path: PathBuf::from(config_path("/valid/foo/cookbook.yml")),
            environment: vec!["BAKE_CPUS".to_owned()],
            run: String::from("test"),
            ..Default::default()
        };

        // SAFETY: Test code - no other test reads or writes BAKE_CPUS
        unsafe { std::env::remove_var("BAKE_CPUS") };
        let unset = recipe.get_self_hash().unwrap();
        // SAFETY: as above
        unsafe { std::env::set_var("BAKE_CPUS", "4") };
        let set = recipe.get_self_hash().unwrap();
        // SAFETY: as above
        unsafe { std::env::remove_var("BAKE_CPUS") };

        assert_eq!(unset, set);
    }

    #[test]
    fn test_cpus_kept_raw_and_out_of_hash() {
        let recipe: Recipe = serde_yaml::from_str("run: test\ncpus: {min: 6, max: 4}").unwrap();
        assert!(recipe.cpus.is_some());

        let base = Recipe {
            config_path: PathBuf::from(config_path("/valid/foo/cookbook.yml")),
            run: String::from("test"),
            ..Default::default()
        };
        let with_cpus = Recipe {
            cpus: Some(serde_yaml::Value::from(4)),
            ..base.clone()
        };
        assert_eq!(
            base.get_self_hash().unwrap(),
            with_cpus.get_self_hash().unwrap()
        );
    }
}
