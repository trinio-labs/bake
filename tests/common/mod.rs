use std::{
    collections::BTreeMap,
    os::unix::process::CommandExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

use indexmap::IndexMap;
use tempfile::TempDir;

use bake::project::{
    BakeProject, Cookbook, Recipe, RecipeCacheConfig,
    config::{CacheConfig, LocalCacheConfig, ToolConfig},
    graph::RecipeDependencyGraph,
};
use rand::distr::{Alphanumeric, SampleString};

/// Helper function to create a BakeProject with a specific ToolConfig for testing
#[allow(dead_code)]
pub fn create_test_project_with_config(tool_config: ToolConfig) -> Arc<BakeProject> {
    let temp_dir = TempDir::new().expect("Failed to create temp directory");
    let project_root_path = temp_dir.path().to_path_buf();

    // Leak the temp_dir to prevent it from being dropped during tests
    Box::leak(Box::new(temp_dir));

    Arc::new(BakeProject {
        name: "test_project".to_string(),
        cookbooks: BTreeMap::new(),
        recipe_dependency_graph: RecipeDependencyGraph::default(),
        description: Some("A test project".to_string()),
        variables: IndexMap::new(),
        overrides: BTreeMap::new(),
        processed_variables: IndexMap::new(),
        environment: Vec::new(),
        config: tool_config,
        root_path: project_root_path,
        template_registry: BTreeMap::new(),
        helper_registry: BTreeMap::new(),
    })
}

/// Helper function to create a BakeProject with default configuration for testing
#[allow(dead_code)]
pub fn create_default_test_project() -> Arc<BakeProject> {
    let tool_config = ToolConfig {
        cache: CacheConfig {
            local: LocalCacheConfig {
                enabled: true,
                path: None,
                compression_level: 1,
            },
            remotes: None,
            order: vec!["local".to_string()],
        },
        ..ToolConfig::default()
    };
    create_test_project_with_config(tool_config)
}

/// Test project builder for creating projects with cookbooks and recipes
#[allow(dead_code)]
pub struct TestProjectBuilder {
    pub project: BakeProject,
}

#[allow(dead_code)]
impl TestProjectBuilder {
    pub fn new() -> Self {
        let temp_dir = std::env::temp_dir().join(Alphanumeric.sample_string(&mut rand::rng(), 16));
        std::fs::create_dir_all(&temp_dir).unwrap();
        let project = BakeProject {
            name: "test".to_owned(),
            cookbooks: BTreeMap::new(),
            description: Some("".to_owned()),
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            environment: vec![],
            config: ToolConfig::default(),
            root_path: temp_dir,
            recipe_dependency_graph: Default::default(),
            template_registry: BTreeMap::new(),
            helper_registry: BTreeMap::new(),
        };
        Self { project }
    }

    pub fn with_cookbook(mut self, name: &str, recipes: &[&str]) -> Self {
        let config_path = self.project.root_path.join(format!("{name}.yml"));
        let recipes: BTreeMap<String, Recipe> = recipes
            .iter()
            .map(|recipe| {
                (
                    String::from(*recipe),
                    Recipe {
                        name: String::from(*recipe),
                        project_root: self.project.root_path.clone(),
                        cookbook: name.to_owned(),
                        description: None,
                        tags: vec![],
                        dependencies: None,
                        cache: Default::default(),
                        environment: vec![],
                        variables: IndexMap::new(),
                        overrides: BTreeMap::new(),
                        processed_variables: IndexMap::new(),
                        run: format!("echo Hello from recipe {recipe}"),
                        run_status: Default::default(),
                        cpus: None,
                        config_path: config_path.clone(),
                        template: None,
                        parameters: std::collections::BTreeMap::new(),
                    },
                )
            })
            .collect();

        let cookbook = Cookbook {
            name: name.to_owned(),
            environment: vec![],
            tags: vec![],
            variables: IndexMap::new(),
            overrides: BTreeMap::new(),
            processed_variables: IndexMap::new(),
            recipes,
            config_path: config_path.clone(),
            fully_loaded: true,
        };

        self.project
            .cookbooks
            .insert(cookbook.name.clone(), cookbook);

        self
    }

    pub fn with_dependency(mut self, recipe_fqn: &str, dependency_fqn: &str) -> Self {
        if let Some((cookbook_name, recipe_name)) = recipe_fqn.split_once(':') {
            if let Some(cookbook) = self.project.cookbooks.get_mut(cookbook_name) {
                if let Some(recipe) = cookbook.recipes.get_mut(recipe_name) {
                    if recipe.dependencies.is_none() {
                        recipe.dependencies = Some(Vec::new());
                    }
                    recipe
                        .dependencies
                        .as_mut()
                        .unwrap()
                        .push(dependency_fqn.to_string());
                } else {
                    panic!(
                        "Recipe '{recipe_name}' not found in cookbook '{cookbook_name}' for adding dependency"
                    );
                }
            } else {
                panic!(
                    "Cookbook '{cookbook_name}' not found for adding dependency to recipe '{recipe_fqn}'"
                );
            }
        } else {
            panic!("Invalid recipe FQN '{recipe_fqn}' for adding dependency");
        }
        self
    }

    pub fn build(mut self) -> BakeProject {
        self.project
            .recipe_dependency_graph
            .populate_from_cookbooks(&self.project.cookbooks)
            .expect("Test project graph setup failed during build");
        self.project
    }

    pub fn with_recipe_cache_outputs(mut self, recipe_fqn: &str, outputs: Vec<String>) -> Self {
        self.recipe_mut(recipe_fqn).cache = Some(RecipeCacheConfig {
            outputs,
            ..Default::default()
        });
        self
    }

    pub fn with_recipe_run(mut self, recipe_fqn: &str, run: &str) -> Self {
        self.recipe_mut(recipe_fqn).run = run.to_owned();
        self
    }

    /// Sets the recipe's raw `cpus` value from YAML text, such as `3` or `{min: 1, max: 9}`.
    pub fn with_recipe_cpus(mut self, recipe_fqn: &str, cpus: &str) -> Self {
        self.recipe_mut(recipe_fqn).cpus = Some(serde_yaml::from_str(cpus).unwrap());
        self
    }

    fn recipe_mut(&mut self, recipe_fqn: &str) -> &mut Recipe {
        let (cookbook_name, recipe_name) = recipe_fqn
            .split_once(':')
            .unwrap_or_else(|| panic!("Invalid recipe FQN '{recipe_fqn}'"));
        let cookbook = self
            .project
            .cookbooks
            .get_mut(cookbook_name)
            .unwrap_or_else(|| {
                panic!("Cookbook '{cookbook_name}' not found in TestProjectBuilder")
            });
        cookbook.recipes.get_mut(recipe_name).unwrap_or_else(|| {
            panic!(
                "Recipe '{recipe_name}' not found in cookbook '{cookbook_name}' in TestProjectBuilder"
            )
        })
    }
}

impl Default for TestProjectBuilder {
    fn default() -> Self {
        Self::new()
    }
}

/// Helper to create a dummy file for testing
#[allow(dead_code)]
pub async fn create_dummy_file(path: &std::path::PathBuf) -> anyhow::Result<()> {
    use tokio::fs::File;
    use tokio::io::AsyncWriteExt;

    let mut file = File::create(path).await?;
    file.write_all(b"test data").await?;
    Ok(())
}

/// A project whose cookbook `app` has `recipes`, each a `(name, run)` pair, and
/// whose bake config also has the `config` lines, such as `fastFail: true`.
#[allow(dead_code)]
pub fn project(config: &[&str], recipes: &[(&str, &str)]) -> TempDir {
    let mut cookbook = String::new();
    for (name, run) in recipes {
        cookbook += &format!("  {name}:\n    run: |\n");
        for line in run.lines() {
            cookbook += &format!("      {line}\n");
        }
    }
    project_with_cookbook(config, &cookbook)
}

/// A project whose cookbook `app` has the recipes written as YAML in `recipes`,
/// each key indented by two spaces, and whose bake config also has the `config` lines.
#[allow(dead_code)]
pub fn project_with_cookbook(config: &[&str], recipes: &str) -> TempDir {
    let dir = TempDir::new().unwrap();
    std::fs::create_dir(dir.path().join("app")).unwrap();
    let mut bake_yml = "name: lifecycle\nconfig:\n  update:\n    enabled: false\n".to_owned();
    for line in config {
        bake_yml += &format!("  {line}\n");
    }
    std::fs::write(dir.path().join("bake.yml"), bake_yml).unwrap();
    std::fs::write(
        dir.path().join("app/cookbook.yml"),
        format!("name: app\nrecipes:\n{recipes}"),
    )
    .unwrap();
    dir
}

/// The `bake` binary baking `target` in `project` with `stdin` as its standard input.
/// It does not inherit `BAKE_CPUS`, so a test runner started by bake does not lower
/// its capacity, and it takes no machine slots, so it never uses the user's machine ledger
/// in `~/.bake`.
#[allow(dead_code)]
pub fn bake_recipe(project: &Path, target: &str, stdin: Stdio) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_bake"));
    cmd.args(["-p", project.to_str().unwrap(), target])
        .env_remove("BAKE_CPUS")
        .env("BAKE_NO_MACHINE_LIMIT", "1")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // On macOS std creates a pipe and only then marks it close-on-exec, so bake can inherit
    // a pipe another test is setting up at that moment and hold it open while it runs, which
    // delays the end of that test's output. Bake needs no descriptor above standard error.
    // SAFETY: sysconf has no preconditions.
    let open_max = unsafe { libc::sysconf(libc::_SC_OPEN_MAX) } as libc::c_int;
    // SAFETY: close is async-signal-safe and allocates nothing.
    unsafe {
        cmd.pre_exec(move || {
            for fd in 3..open_max {
                libc::close(fd);
            }
            Ok(())
        });
    }
    cmd
}

/// Everything bake printed, stdout first.
#[allow(dead_code)]
pub fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Waits for `child` to exit and collects its output, killing it and failing
/// the test if it is still running after `timeout`.
#[allow(dead_code)]
pub fn output_within(child: Child, timeout: Duration) -> Output {
    let pid = child.id() as libc::pid_t;
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(child.wait_with_output()));
    match rx.recv_timeout(timeout) {
        Ok(output) => output.unwrap(),
        Err(_) => {
            // SAFETY: kill has no memory-safety preconditions.
            unsafe { libc::kill(pid, libc::SIGKILL) };
            panic!("bake did not finish within {timeout:?}");
        }
    }
}

/// Starts the `bake` binary on `target` in `project` without waiting for it.
#[allow(dead_code)]
pub fn start_bake(project: &Path, target: &str) -> Child {
    bake_recipe(project, target, Stdio::null()).spawn().unwrap()
}

/// The pids written, one per line, to `file` in the cookbook directory of `project`.
#[allow(dead_code)]
pub fn pids(project: &Path, file: &str) -> Vec<libc::pid_t> {
    pids_at(&project.join("app").join(file))
}

#[allow(dead_code)]
pub fn pids_at(path: &Path) -> Vec<libc::pid_t> {
    // `echo` writes a pid and its newline at once, so a line is never partial.
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(|line| line.parse().unwrap())
        .collect()
}

/// The first pid a recipe command writes to `file`, waiting up to 10 s for it.
#[allow(dead_code)]
pub fn pid_in(project: &Path, file: &str) -> libc::pid_t {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(&pid) = pids(project, file).first() {
            return pid;
        }
        assert!(Instant::now() < deadline, "{file} not written within 10 s");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Whether no process has id `pid`, not even an unreaped zombie. Bake exits
/// only once every process in a cancelled command's group has been reaped, so
/// this needs no settling time.
#[allow(dead_code)]
pub fn gone(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 sends nothing; kill only checks that `pid` exists.
    let exists = unsafe { libc::kill(pid, 0) } == 0;
    !exists && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
}

/// When a test fails, kills bake and every process, and process group, whose
/// id a recipe command wrote to one of `pid_files`, so none outlives the test.
#[allow(dead_code)]
pub struct Leftovers {
    bake: libc::pid_t,
    pid_files: Vec<PathBuf>,
}

#[allow(dead_code)]
impl Leftovers {
    pub fn new(bake: &Child, project: &Path, pid_files: &[&str]) -> Self {
        Leftovers {
            bake: bake.id() as libc::pid_t,
            pid_files: pid_files
                .iter()
                .map(|file| project.join("app").join(file))
                .collect(),
        }
    }
}

impl Drop for Leftovers {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        // SAFETY: kill and killpg have no memory-safety preconditions.
        unsafe { libc::kill(self.bake, libc::SIGKILL) };
        for pid in self.pid_files.iter().flat_map(|path| pids_at(path)) {
            // SAFETY: as above.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
                libc::kill(pid, libc::SIGKILL);
            }
        }
    }
}

/// The file, in a recipe's working directory, that [`logged_run`] commands append to.
#[allow(dead_code)]
pub const EVENTS: &str = "events.log";

/// A recipe command that appends `start <name> <BAKE_CPUS>` to [`EVENTS`], sleeps
/// `seconds`, then appends `end <name> <BAKE_CPUS>`. Appends of one short line are atomic,
/// so the order of the lines is the order of the events.
#[allow(dead_code)]
pub fn logged_run(name: &str, seconds: f64) -> String {
    format!(
        "echo \"start {name} $BAKE_CPUS\" >> {EVENTS}\nsleep {seconds}\necho \"end {name} $BAKE_CPUS\" >> {EVENTS}"
    )
}

/// The lines of an event log, oldest first.
#[allow(dead_code)]
pub fn events(path: &Path) -> Vec<String> {
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// The index of the first event that is `event` or starts with `event` and a space.
#[allow(dead_code)]
pub fn position(events: &[String], event: &str) -> usize {
    events
        .iter()
        .position(|line| line == event || line.starts_with(&format!("{event} ")))
        .unwrap_or_else(|| panic!("no {event:?} in {events:?}"))
}

/// The `BAKE_CPUS` value `recipe` logged when it started.
#[allow(dead_code)]
pub fn cpus_of(events: &[String], recipe: &str) -> u32 {
    let start = &events[position(events, &format!("start {recipe}"))];
    start.rsplit(' ').next().unwrap().parse().unwrap()
}

/// The most commands, and the most cores of CPU grants, that were running at once
/// according to the `start` and `end` events.
#[allow(dead_code)]
pub fn peak(events: &[String]) -> (usize, u32) {
    let (mut commands, mut cores, mut peak_commands, mut peak_cores) = (0usize, 0u32, 0, 0);
    for line in events {
        let fields: Vec<&str> = line.split(' ').collect();
        let (kind, cpus) = match fields.as_slice() {
            [kind, _, cpus] => (*kind, cpus.parse::<u32>().unwrap()),
            _ => continue,
        };
        match kind {
            "start" => (commands, cores) = (commands + 1, cores + cpus),
            "end" => (commands, cores) = (commands - 1, cores - cpus),
            _ => continue,
        }
        peak_commands = peak_commands.max(commands);
        peak_cores = peak_cores.max(cores);
    }
    (peak_commands, peak_cores)
}

/// The cores bake sees on this machine.
#[allow(dead_code)]
pub fn cores() -> u32 {
    std::thread::available_parallelism().unwrap().get() as u32
}
