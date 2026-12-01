use std::{
    collections::{BTreeMap, HashSet},
    io::{IsTerminal, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{Semaphore, broadcast, oneshot};

use anyhow::bail;
use console::{Color, style};
use indicatif::{MultiProgress, ProgressBar};
use log::debug;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{ChildStderr, ChildStdout},
    signal::unix::{Signal, SignalKind, signal},
    task::{JoinHandle, JoinSet},
};

use crate::{
    cache::{Cache, CacheResult},
    execution_plan,
    project::{BakeProject, Recipe, RunStatus, Status, config::ToolConfig, hashing::RecipeHasher},
};

/// Bakes a project by running all recipes and their dependencies.
///
/// # Arguments
/// * `project` - An `Arc` wrapped `BakeProject` instance containing project configuration and recipes.
/// * `cache` - A `Cache` instance for recipe execution caching.
/// * `execution_plan` - A pre-computed execution plan containing the recipes to execute in dependency order.
/// * `show_plan` - Whether to show the full execution plan details.
///
pub async fn bake(
    project: Arc<BakeProject>,
    cache: Cache,
    execution_plan: Vec<Vec<Recipe>>,
    show_plan: bool,
) -> anyhow::Result<()> {
    // Create .bake directories
    project.create_project_bake_dirs()?;

    if execution_plan.is_empty() {
        println!("No recipes to bake in the project.");
        return Ok(());
    }

    // Display execution plan based on flags
    if show_plan {
        execution_plan::display_full_execution_plan(&execution_plan)?;
    }

    // Display parallel execution settings in verbose mode
    if project.config.verbose {
        let available_parallelism = std::thread::available_parallelism().unwrap().get();
        let effective_max_parallel = project.config.effective_max_parallel();
        println!(
            "🔧 Parallel Execution: {} threads (system: {}, reserved: {}, effective: {})",
            effective_max_parallel,
            available_parallelism,
            project.config.reserved_threads,
            effective_max_parallel
        );
    }

    // Compute action keys (hashes) for all recipes upfront
    let mut hasher = RecipeHasher::new(&project);
    let mut recipe_hashes = BTreeMap::new();
    for level in &execution_plan {
        for recipe in level {
            let recipe_fqn = recipe.full_name();
            let hash = hasher.hash_for(&recipe_fqn)?;
            recipe_hashes.insert(recipe_fqn, hash);
        }
    }
    let recipe_hashes = Arc::new(recipe_hashes);

    let arc_cache = Arc::new(cache);
    let multi_progress = Arc::new(MultiProgress::new());
    let execution_results: Arc<Mutex<BTreeMap<String, RunStatus>>> =
        Arc::new(Mutex::new(BTreeMap::new()));

    let commands = Arc::new(Commands::new()); // Also signals Ctrl+C and fast_fail to the tasks.
    // Listened to for the whole run, so a signal between levels is not lost.
    let mut interrupt = signal(SignalKind::interrupt())?;
    let mut terminate = signal(SignalKind::terminate())?;
    let mut overall_success = true;

    for (level_idx, level_recipes) in execution_plan.into_iter().enumerate() {
        if level_recipes.is_empty() {
            continue;
        }
        debug!(
            "Baking level {}: {} recipes",
            level_idx,
            level_recipes.len()
        );

        let mut level_join_set = JoinSet::new();
        let semaphore = Arc::new(Semaphore::new(project.config.effective_max_parallel()));

        for recipe_to_run in level_recipes {
            let arc_project_clone = project.clone();
            let arc_cache_clone = arc_cache.clone();
            let multi_progress_clone = multi_progress.clone();
            let results_clone = execution_results.clone();
            let semaphore_clone = semaphore.clone();
            let recipe_hashes_clone = recipe_hashes.clone();
            let commands_clone = commands.clone();
            let mut task_outer_cancel_rx = commands.cancel_tx.subscribe();

            level_join_set.spawn(async move {
                let recipe_fqn = recipe_to_run.full_name();

                // Create the progress bar option for this task.
                let progress_bar_owner = if !arc_project_clone.config.verbose {
                    Some(
                        multi_progress_clone.add(
                            ProgressBar::new_spinner()
                                .with_message(format!("Baking recipe {recipe_fqn}...")),
                        ),
                    )
                } else {
                    None
                };
                // Clone it for manage_single_recipe_execution if it will be moved there.
                let progress_bar_for_manage = progress_bar_owner.clone();

                // Listen for cancellation during manage_single_recipe_execution
                let final_status = tokio::select! {
                    biased;
                    _ = task_outer_cancel_rx.recv() => { // Use the task-specific receiver
                        if let Some(pb) = progress_bar_owner.as_ref() { // Borrow the original owner
                            pb.finish_with_message(format!(
                                "Baking recipe {}... {} (cancelled by signal)",
                                recipe_fqn,
                                style("∅").yellow()
                            ));
                        }
                        RunStatus {
                            status: Status::Error,
                            output: "Cancelled by signal (e.g. Ctrl+C or fast_fail)".to_string(),
                        }
                    }
                    // Pass the cloned progress_bar to manage_single_recipe_execution.
                    status = manage_single_recipe_execution(
                        recipe_to_run.clone(),
                        arc_project_clone,
                        arc_cache_clone,
                        recipe_hashes_clone,
                        semaphore_clone,
                        commands_clone,
                        progress_bar_for_manage, // Pass the clone that can be moved
                    ) => status,
                };

                results_clone
                    .lock()
                    .unwrap()
                    .insert(recipe_fqn.clone(), final_status.clone());
                final_status
            });
        }

        // Level processing loop: Simplified select! and centralized fast-fail logic.
        let mut level_failed_due_to_error_or_panic = false;
        // Written only once the level's commands are no longer running.
        let mut task_panics = Vec::new();
        while let Some(join_result) = tokio::select! {
            biased;
            // Prefer a cancel signal over the next completed task.
            _ = cancel_requested(&mut interrupt, &mut terminate) => {
                let unstopped = cancel_level(&commands, &mut level_join_set).await;
                // Ignores a failed write: bake exits non-zero either way.
                let _ = writeln!(std::io::stdout(), "Cancel requested, stopped running recipes.");
                report_level_problems(&task_panics, &unstopped);
                bail!("Bake process cancelled by user.");
            },
            // Then, process the next completed task.
            res = level_join_set.join_next() => res,
        } {
            match join_result {
                Ok(recipe_final_status) => {
                    debug!("Recipe finished: {recipe_final_status:?}");
                    if recipe_final_status.status == Status::Error {
                        overall_success = false;
                        level_failed_due_to_error_or_panic = true;
                    }
                }
                Err(join_err) => {
                    debug!("Task join error: {join_err:?}");
                    if !join_err.is_cancelled() {
                        overall_success = false;
                        level_failed_due_to_error_or_panic = true;
                        task_panics.push(format!("A baking task panicked: {join_err}"));
                    }
                }
            }
            // If fast_fail is enabled and an error/panic occurred, stop the level and bail.
            if level_failed_due_to_error_or_panic && project.config.fast_fail {
                break;
            }
        }
        debug!("Finished processing level {level_idx} tasks.");

        // Centralized fast-fail bail for the current level.
        let fast_failed = project.config.fast_fail && !overall_success;
        let unstopped = if fast_failed {
            cancel_level(&commands, &mut level_join_set).await
        } else {
            Vec::new()
        };
        report_level_problems(&task_panics, &unstopped);
        if fast_failed {
            handle_fast_fail_for_level(&execution_results, level_idx)?;
        }
    }

    // Final error reporting based on execution_results.
    process_final_results(&execution_results, overall_success)?;

    Ok(())
}

/// How long a cancelled run's commands have to stop after SIGTERM before whatever remains in
/// their process groups is killed with SIGKILL.
const CANCEL_GRACE: Duration = Duration::from_secs(5);

/// How often a cancelled run checks whether its commands have stopped.
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Resolves when bake receives SIGINT (Ctrl-C) or SIGTERM.
async fn cancel_requested(interrupt: &mut Signal, terminate: &mut Signal) {
    tokio::select! {
        _ = interrupt.recv() => {}
        _ = terminate.recv() => {}
    }
}

/// Cancels the run at the current level, on SIGINT, SIGTERM or a fast-fail.
///
/// No command starts from now on and the level's recipe tasks are aborted. The process group
/// of every command whose recipe is in progress gets SIGTERM. Once [`CANCEL_GRACE`] has passed,
/// each of those groups that still has a process gets SIGKILL, whether or not the command
/// itself has exited, since a process it started can outlive it. Waits up to another
/// [`CANCEL_GRACE`] for those groups to empty, then returns the ones that still have processes
/// bake may not signal. Returns once the exit of every command the run started has been
/// reported, so no reaper thread outlives bake.
///
/// Writes nothing, so a stalled reader of bake's output cannot hold up stopping the commands;
/// the caller reports once this returns.
async fn cancel_level(commands: &Commands, tasks: &mut JoinSet<RunStatus>) -> Vec<libc::pid_t> {
    let mut groups = commands.stop_starting();
    tasks.abort_all();

    // A group found empty is dropped as soon as it is found: it never refills, and its id may
    // be reused.
    groups.retain(|&pgid| signal_group(pgid, libc::SIGTERM));
    wait_for_groups_to_empty(&mut groups).await;
    groups.retain(|&pgid| signal_group(pgid, libc::SIGKILL));
    wait_for_groups_to_empty(&mut groups).await;

    // The commands are bake's own children, so SIGKILL has reached every one still running.
    while !commands.all_exited() {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
    while tasks.join_next().await.is_some() {}
    groups
}

/// Writes to stderr what went wrong while a level ran or was cancelled: each recipe task that
/// panicked and each process group a cancel could not empty. Called only once the level's
/// commands are no longer running, so a stalled reader of stderr cannot delay stopping them.
/// A failed write is ignored.
fn report_level_problems(task_panics: &[String], unstopped_groups: &[libc::pid_t]) {
    let mut stderr = std::io::stderr();
    for message in task_panics {
        let _ = writeln!(stderr, "{message}");
    }
    if !unstopped_groups.is_empty() {
        let ids: Vec<String> = unstopped_groups
            .iter()
            .map(|pgid| pgid.to_string())
            .collect();
        let _ = writeln!(
            stderr,
            "Warning: bake could not stop the processes left in process group(s) {}.",
            ids.join(", ")
        );
    }
}

/// Waits up to [`CANCEL_GRACE`] for every process group in `groups` to empty, dropping each
/// one found empty.
async fn wait_for_groups_to_empty(groups: &mut Vec<libc::pid_t>) {
    let deadline = Instant::now() + CANCEL_GRACE;
    while !groups.is_empty() && Instant::now() < deadline {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
        groups.retain(|&pgid| signal_group(pgid, 0));
    }
}

/// Sends `signal` to process group `pgid`; signal 0 only checks the group. Returns `false`
/// once no process is left in the group (`ESRCH`), which is not an error. A group whose only
/// processes are unreaped zombies still exists (macOS answers `EPERM` for it).
fn signal_group(pgid: libc::pid_t, signal: libc::c_int) -> bool {
    // SAFETY: killpg has no memory-safety preconditions.
    let sent = unsafe { libc::killpg(pgid, signal) } == 0;
    sent || std::io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// The recipe commands a run has started, shared by the recipe tasks that start them and by
/// [`cancel_level`], which stops them.
struct Commands {
    state: Mutex<CommandsState>,
    /// Tells recipe tasks the run is cancelled, so one still waiting for a cache lookup or an
    /// execution slot gives up.
    cancel_tx: broadcast::Sender<()>,
}

#[derive(Default)]
struct CommandsState {
    /// Set once the run is cancelled; no command starts after that.
    cancelled: bool,
    /// The process group of each command whose recipe is in progress. These are the groups a
    /// cancel signals.
    groups: HashSet<libc::pid_t>,
    /// The process id of each started command whose exit has not been reported yet. A cancel
    /// waits for this to empty.
    unreported: HashSet<libc::pid_t>,
}

/// Removes a command's process group from the registry when dropped, which happens on every way
/// out of [`Commands::run`]: a return, a panic unwinding through it, or its task being aborted.
/// A finished command's group id may be reused, so it must never stay registered. Removing it
/// on an abort is safe: a cancel copies the groups in [`Commands::stop_starting`] before it
/// aborts any task, and its wait for exit reports reads `unreported`, not `groups`.
struct Registered<'a> {
    commands: &'a Commands,
    pgid: libc::pid_t,
}

impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.commands.lock().groups.remove(&self.pgid);
    }
}

impl Commands {
    fn new() -> Self {
        Commands {
            state: Mutex::default(),
            cancel_tx: broadcast::Sender::new(1),
        }
    }

    /// Locks the registry, even after a recipe task panicked while holding it, so that a panic
    /// cannot stop a cancel or the recording of an exit. Every critical section leaves the
    /// registry consistent: a panic while spawning happens before the command starts, and
    /// every other section is a single insert, update or removal.
    fn lock(&self) -> MutexGuard<'_, CommandsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a recipe's command like [`run_recipe`], tracking its process group so that
    /// [`cancel_level`] can stop it. Refuses to start the command once the run is cancelled.
    async fn run(
        self: &Arc<Self>,
        recipe: &Recipe,
        log_file_path: PathBuf,
        config: &ToolConfig,
    ) -> Result<RecipeRunResult, String> {
        let mut running = {
            // Held while spawning, so a command either starts before a cancel takes its
            // snapshot of the groups or does not start at all.
            let mut state = self.lock();
            if state.cancelled {
                return Err(format!(
                    "Recipe {} was not started because the run was cancelled",
                    recipe.full_name()
                ));
            }
            let running = spawn_recipe(recipe, log_file_path, config)?;
            state.groups.insert(running.pid);
            state.unreported.insert(running.pid);
            running
        };
        let pgid = running.pid;
        let _registered = Registered {
            commands: self,
            pgid,
        };

        // The exit report is forwarded by a task of its own, which records it even when a
        // cancel aborts this recipe's task.
        let (exit_tx, exit) = oneshot::channel();
        let reaped = std::mem::replace(&mut running.exit, exit);
        let commands = Arc::clone(self);
        tokio::spawn(async move {
            let reported = reaped
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)));
            commands.lock().unreported.remove(&pgid);
            // The recipe's task may be gone; the exit is recorded above either way.
            let _ = exit_tx.send(reported);
        });

        wait_recipe(recipe, running, config).await
    }

    /// Refuses every later start, tells the recipe tasks the run is cancelled and returns the
    /// process groups of the commands whose recipes are in progress.
    fn stop_starting(&self) -> Vec<libc::pid_t> {
        let mut state = self.lock();
        state.cancelled = true;
        self.cancel_tx.send(()).ok();
        state.groups.iter().copied().collect()
    }

    /// Whether the exit of every command the run started has been reported.
    fn all_exited(&self) -> bool {
        self.lock().unreported.is_empty()
    }
}

/// Handles fast-fail logic for a specific level
fn handle_fast_fail_for_level(
    execution_results: &Arc<Mutex<BTreeMap<String, RunStatus>>>,
    level_idx: usize,
) -> anyhow::Result<()> {
    let errors = execution_results
        .lock()
        .map_err(|e| anyhow::anyhow!("Failed to acquire lock on execution results: {}", e))?;
    let failed_recipe_msgs: Vec<String> = errors
        .iter()
        .filter(|(_, status)| status.status == Status::Error)
        .map(|(fqn, status)| {
            format!(
                "  - Recipe '{}': {}",
                fqn,
                status.output.lines().next().unwrap_or("failed")
            )
        })
        .collect();

    if !failed_recipe_msgs.is_empty() {
        bail!(
            "Fast fail triggered due to error(s) in level {}:
{}
Aborting bake.",
            level_idx,
            failed_recipe_msgs.join("\n")
        );
    } else {
        // This case might happen if a panic occurred that wasn't directly tied to a recipe result,
        // or if a cancellation signal was processed before any recipe error.
        bail!("Fast fail triggered in level {}, aborting bake.", level_idx);
    }
}

/// Processes final results and reports errors
fn process_final_results(
    execution_results: &Arc<Mutex<BTreeMap<String, RunStatus>>>,
    overall_success: bool,
) -> anyhow::Result<()> {
    if !overall_success {
        let locked_results = execution_results
            .lock()
            .map_err(|e| anyhow::anyhow!("Failed to acquire lock on execution results: {}", e))?;
        let final_errors: Vec<String> = locked_results
            .iter()
            .filter_map(|(fqn, status_obj)| {
                if status_obj.status == Status::Error {
                    Some(format!(
                        "  - Recipe '{}' failed: {}",
                        fqn,
                        status_obj.output.trim_end_matches('\n')
                    ))
                } else {
                    None
                }
            })
            .collect();

        if !final_errors.is_empty() {
            bail!(
                "Bake completed with errors:
{}",
                final_errors.join("\n")
            );
        } else {
            // This case can occur if overall_success is false due to a cancellation or panic
            // not directly tied to a specific recipe's error output, or if fast_fail bailed early
            // but somehow didn't produce specific error messages above.
            bail!("Bake process failed or was cancelled without specific recipe errors reported.");
        }
    }
    Ok(())
}

/// Manages the execution of a single recipe, including caching, running, progress, and cancellation.
///
/// Only the recipe's own process holds one of the `execution_permits`. Cache lookups (which
/// may download and restore outputs from a remote store) and the upload after a successful run
/// happen outside the permit: they are network-bound, the cache already bounds its own transfer
/// concurrency, and holding an execution slot during a slow restore would starve recipes that
/// are ready to run.
async fn manage_single_recipe_execution(
    recipe_to_run: Recipe,
    project: Arc<BakeProject>,
    cache: Arc<Cache>,
    recipe_hashes: Arc<BTreeMap<String, String>>,
    execution_permits: Arc<Semaphore>,
    commands: Arc<Commands>,
    progress_bar: Option<ProgressBar>,
) -> RunStatus {
    let mut cancel_rx = commands.cancel_tx.subscribe(); // Receiver for cancellation signals
    let recipe_fqn = recipe_to_run.full_name();
    let mut run_status = RunStatus {
        status: Status::Idle,
        output: String::new(),
    };

    tokio::select! {
        biased; // Prioritize cancellation check
        _ = cancel_rx.recv() => {
            if let Some(pb) = progress_bar.as_ref() {
                pb.finish_with_message(format!(
                    "Baking recipe {}... {} (cancelled)",
                    recipe_fqn,
                    style("∅").yellow()
                ));
            }
            run_status.status = Status::Error;
            run_status.output = "Cancelled by user or fast_fail".to_string();
        }
        _ = async {
            // Check cache for the recipe.
            if recipe_to_run.cache.is_some() {
                // Get the action key (hash) for this recipe
                let action_key = recipe_hashes
                    .get(&recipe_fqn)
                    .expect("Recipe hash should have been computed");

                match cache.get(action_key, &recipe_fqn).await {
                    Ok(CacheResult::Hit { stdout: _, stderr: _, exit_code: _ }) => {
                        if let Some(pb) = progress_bar.as_ref() {
                            pb.finish_with_message(format!(
                                "Baking recipe {}... {} (cached)",
                                recipe_fqn,
                                console::style("✓").green()
                            ));
                        } else if project.config.verbose {
                            println!("{}: {} (cached)", recipe_fqn, console::style("✓").green());
                        }
                        run_status.status = Status::Done;
                        return; // Return from the async block, not the whole function
                    }
                    Ok(CacheResult::Miss) => {
                        debug!("Cache miss for recipe: {recipe_fqn}. Proceeding with execution.");
                        // If it's a miss, we simply proceed to run the recipe normally.
                    }
                    Err(e) => {
                        debug!("Cache check error for recipe {}: {}. Proceeding with execution.", recipe_fqn, e);
                        // On cache error, proceed with execution
                    }
                }
            }

            // If not cached (i.e., CacheResult::Miss was matched and fell through) or cache is disabled, run the recipe.
            let permit = match execution_permits.acquire_owned().await {
                Ok(permit) => permit,
                Err(_) => {
                    run_status.status = Status::Error;
                    run_status.output = "Semaphore closed".to_string();
                    return;
                }
            };
            run_status.status = Status::Running;
            if let Some(pb) = progress_bar.as_ref() {
                pb.set_message(format!("Baking recipe {recipe_fqn}... (running)"));
            }
            let run_result = commands.run(
                &recipe_to_run,
                project.get_recipe_log_path(&recipe_fqn),
                &project.config
            ).await.and_then(|result| {
                if result.exit_code == 0 {
                    Ok(result)
                } else {
                    Err(format!("Recipe {} failed with exit code {}", recipe_fqn, result.exit_code))
                }
            });
            // Released before the cache upload so the slot goes to the next runnable recipe.
            drop(permit);
            match run_result {
                Ok(result) => {
                    run_status.status = Status::Done;
                    if recipe_to_run.cache.is_some() { // Try to cache if successful run
                        // Get the action key (hash) for this recipe
                        let action_key = recipe_hashes
                            .get(&recipe_fqn)
                            .expect("Recipe hash should have been computed");

                        // Collect output paths from recipe cache configuration
                        let output_paths: Vec<PathBuf> = if let Some(ref cache_config) = recipe_to_run.cache {
                            cache_config
                                .outputs
                                .iter()
                                .map(|output| {
                                    // Resolve output path relative to cookbook directory
                                    let base_dir = recipe_to_run
                                        .config_path
                                        .parent()
                                        .unwrap_or_else(|| std::path::Path::new("."));
                                    base_dir.join(output)
                                })
                                .collect()
                        } else {
                            vec![]
                        };

                        if let Err(e) = cache.put(action_key, &recipe_fqn, &output_paths, &result.stdout, &result.stderr, result.exit_code).await {
                            let err_msg = format!("Cache store error for {recipe_fqn}: {e}");
                            if let Some(pb) = progress_bar.as_ref() { pb.println(&err_msg); } else { println!("{err_msg}"); }
                        }
                    }
                    if let Some(pb) = progress_bar.as_ref() {
                        pb.finish_with_message(format!(
                            "Baking recipe {}... {}",
                            recipe_fqn,
                            console::style("✓").green()
                        ));
                    }
                }
                Err(e) => {
                    run_status.status = Status::Error;
                    run_status.output = e; // e is already a String, no need to clone
                    if let Some(pb) = progress_bar.as_ref() {
                        pb.finish_with_message(format!(
                            "Baking recipe {}... {}",
                            recipe_fqn,
                            console::style("✗").red()
                        ));
                    }
                }
            }
        } => {}
    }
    run_status
}

/// Result of running a recipe's command to completion, whether it succeeded or failed.
pub struct RecipeRunResult {
    pub stdout: String,
    pub stderr: String,
    /// The command's exit code, or -1 when a signal ended it.
    pub exit_code: i32,
    /// User plus system CPU time of the command and of the children it waited for.
    pub cpu_time: Duration,
    pub started: Instant,
    pub exited: Instant,
}

/// A recipe command that has been started.
///
/// The command leads its own process group, so `pid` is also the group id. The id cannot be
/// reused while the command is unreaped or any process remains in its group. The exit is
/// reported as soon as the command ends, independently of `output`, which may keep draining
/// while descendants hold the command's stdout or stderr open.
pub struct RunningCommand {
    /// Process id of the command, which is also its process group id.
    pub pid: libc::pid_t,
    pub started: Instant,
    /// Receives the command's exit from its reaper.
    pub exit: oneshot::Receiver<std::io::Result<CommandExit>>,
    /// Drains stdout and stderr, writes the log file and yields `(stdout, stderr)`.
    pub output: JoinHandle<Result<(String, String), String>>,
}

/// How a recipe command ended, as reported by its reaper.
#[derive(Debug)]
pub struct CommandExit {
    pub status: ExitStatus,
    pub exited: Instant,
    /// User plus system CPU time of the command and of the children it waited for.
    pub cpu_time: Duration,
}

/// Starts a recipe's command in its own process group and returns without waiting for it.
///
/// A dedicated thread is the command's only reaper: it waits for the command with `wait4` and
/// sends the exit status, exit time and CPU time through [`RunningCommand::exit`]. Tokio only
/// reads the command's pipes and never waits on it, since a second reaper would lose the exit
/// status. The command gets an empty standard input when bake's own is a terminal, so a command
/// in a background process group never stops on a terminal read, and bake's standard input
/// otherwise.
///
/// Must be called from within a Tokio runtime.
///
/// # Arguments
/// * `recipe` - The `Recipe` to run.
/// * `log_file_path` - The `PathBuf` where the recipe's output log should be stored.
/// * `config` - The `ToolConfig` containing settings like verbosity and environment cleaning.
pub fn spawn_recipe(
    recipe: &Recipe,
    log_file_path: PathBuf,
    config: &ToolConfig,
) -> Result<RunningCommand, String> {
    debug!("Running recipe: {}", recipe.full_name());
    let env_values: Vec<(String, String)> = recipe
        .environment
        .iter()
        .map(|name| (name.clone(), std::env::var(name).unwrap_or_default()))
        .collect();

    let mut cmd = std::process::Command::new("sh");
    let run_cmd = if config.clean_environment {
        cmd.env_clear().envs(env_values)
    } else {
        &mut cmd
    };
    let stdin = if std::io::stdin().is_terminal() {
        Stdio::null()
    } else {
        Stdio::inherit()
    };

    debug!("Spawning command for recipe: {}", recipe.full_name());
    let started = Instant::now();
    if config.verbose {
        println_recipe(
            "============== Started baking recipe ==============",
            &recipe.full_name(),
        )
    }
    let child = run_cmd
        .current_dir(recipe.config_path.parent().ok_or_else(|| {
            format!(
                "Recipe config path '{}' has no parent directory",
                recipe.config_path.display()
            )
        })?)
        .arg("-c")
        .arg(format!("set -e; {}", recipe.run.clone()))
        .process_group(0)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| {
            format!(
                "Failed to spawn command for recipe '{}': {}",
                recipe.full_name(),
                err
            )
        })?;
    let pid = child.id() as libc::pid_t;
    let (exit_tx, exit) = oneshot::channel();
    let (stdout, stderr) = supervise(child, pid, exit_tx).map_err(|err| {
        // No reaper owns the command, so it is killed and reaped here.
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
        // The status of a command killed during setup is not reported.
        let _ = reap(pid);
        format!(
            "Failed to spawn command for recipe '{}': {}",
            recipe.full_name(),
            err
        )
    })?;
    let output = tokio::spawn(process_output(
        stdout,
        stderr,
        recipe.full_name(),
        log_file_path,
        config.verbose,
    ));

    Ok(RunningCommand {
        pid,
        started,
        exit,
        output,
    })
}

/// Wraps a freshly spawned command's pipes for Tokio, then hands the command to its reaper
/// thread, which sends the command's exit through `exit_tx`.
///
/// On error no reaper owns the command, and the caller must kill and reap it.
fn supervise(
    mut child: std::process::Child,
    pid: libc::pid_t,
    exit_tx: oneshot::Sender<std::io::Result<CommandExit>>,
) -> std::io::Result<(ChildStdout, ChildStderr)> {
    let stdout = ChildStdout::from_std(child.stdout.take().unwrap())?;
    let stderr = ChildStderr::from_std(child.stderr.take().unwrap())?;
    // The reaper owns the child so nothing else can wait on it. Dropping a std `Child` neither
    // waits nor kills.
    std::thread::Builder::new()
        .name(format!("reaper-{pid}"))
        .spawn(move || {
            let _child = child;
            // The receiver may be gone if the caller stopped waiting; the command is reaped anyway.
            let _ = exit_tx.send(reap(pid));
        })?;
    Ok((stdout, stderr))
}

/// Waits for `pid` with `wait4`, retrying when interrupted, and reports how it ended.
fn reap(pid: libc::pid_t) -> std::io::Result<CommandExit> {
    let mut status = 0;
    // SAFETY: rusage is plain data for which all zeroes is a valid value.
    let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid for writes for the duration of the call.
    while unsafe { libc::wait4(pid, &mut status, 0, &mut usage) } == -1 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    let exited = Instant::now();
    let to_duration = |time: libc::timeval| {
        Duration::from_secs(time.tv_sec as u64) + Duration::from_micros(time.tv_usec as u64)
    };
    Ok(CommandExit {
        status: ExitStatus::from_raw(status),
        exited,
        cpu_time: to_duration(usage.ru_utime) + to_duration(usage.ru_stime),
    })
}

/// Runs a recipe's command to completion: waits for its exit, then for its output to be drained
/// and logged. A command that exits non-zero still yields `Ok`, carrying its exit code.
///
/// # Arguments
/// * `recipe` - The `Recipe` to run.
/// * `log_file_path` - The `PathBuf` where the recipe's output log should be stored.
/// * `config` - The `ToolConfig` containing settings like verbosity and environment cleaning.
pub async fn run_recipe(
    recipe: &Recipe,
    log_file_path: PathBuf,
    config: &ToolConfig,
) -> Result<RecipeRunResult, String> {
    let running = spawn_recipe(recipe, log_file_path, config)?;
    wait_recipe(recipe, running, config).await
}

/// Waits for a started recipe command's exit, then for its output to be drained and logged.
async fn wait_recipe(
    recipe: &Recipe,
    running: RunningCommand,
    config: &ToolConfig,
) -> Result<RecipeRunResult, String> {
    let exit = running
        .exit
        .await
        .map_err(std::io::Error::other)
        .and_then(|reaped| reaped)
        .map_err(|e| format!("Failed to wait for recipe '{}': {}", recipe.full_name(), e))?;
    debug!("Process finished for recipe: {}", recipe.full_name());

    let (stdout, stderr) = running.output.await.map_err(|e| {
        format!(
            "Error processing output for recipe '{}': {}",
            recipe.full_name(),
            e
        )
    })??;

    let elapsed = running.started.elapsed();
    if config.verbose {
        println_recipe(
            &format!("============== Finished baking recipe ({elapsed:.2?}) ============="),
            &recipe.full_name(),
        )
    }

    Ok(RecipeRunResult {
        stdout,
        stderr,
        exit_code: exit.status.code().unwrap_or(-1),
        cpu_time: exit.cpu_time,
        started: running.started,
        exited: exit.exited,
    })
}

/// Generates a terminal color based on a string hash.
/// Avoids very dark and very bright colors for better readability.
fn name_to_term_color(string: &str) -> Color {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};

    let mut hasher = DefaultHasher::new();
    string.hash(&mut hasher);
    let hash = hasher.finish();
    let mut color_num = hash % 229;

    // Remove dark and bright colors
    color_num = match color_num {
        0 => 1,
        15..=24 => color_num - 14,
        52..=56 => color_num - 51,
        _ => color_num,
    };

    Color::Color256(color_num as u8)
}

/// Processes the output (stdout and stderr) of a spawned command.
///
/// It collects stdout and stderr separately, optionally prints them to the console if `verbose` is true,
/// and writes the combined output to the specified `log_file_path`.
///
/// # Arguments
/// * `stdout` - The `ChildStdout` stream of the spawned process.
/// * `stderr` - The `ChildStderr` stream of the spawned process.
/// * `recipe_name` - The name of the recipe, used for prefixing verbose output.
/// * `log_file_path` - The `PathBuf` where the combined output log will be written.
/// * `verbose` - A boolean indicating whether to print each line of output to the console.
///
/// # Returns
/// A tuple of (stdout_string, stderr_string)
///
async fn process_output(
    stdout: ChildStdout,
    stderr: ChildStderr,
    recipe_name: String,
    log_file_path: PathBuf,
    verbose: bool,
) -> Result<(String, String), String> {
    let mut join_set = JoinSet::new();
    let stdout_str = Arc::new(Mutex::new(String::new()));
    let stderr_str = Arc::new(Mutex::new(String::new()));

    /// Helper to read lines from a stream, print if verbose, and append to a shared string.
    async fn collect_output<T: AsyncRead + Unpin>(
        output: T,
        recipe_name: String,
        output_string: Arc<Mutex<String>>,
        verbose: bool,
    ) {
        let mut reader = BufReader::new(output).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            if verbose {
                println_recipe(&line, &recipe_name);
            }
            if let Ok(mut output) = output_string.lock() {
                output.push_str(&(line + "\n"));
            }
        }
    }

    join_set.spawn(collect_output(
        stdout,
        recipe_name.clone(),
        stdout_str.clone(),
        verbose,
    ));

    join_set.spawn(collect_output(
        stderr,
        recipe_name.clone(),
        stderr_str.clone(),
        verbose,
    ));

    while (join_set.join_next().await).is_some() {}

    // Get the collected strings
    let stdout_string = stdout_str
        .lock()
        .map_err(|e| format!("Failed to acquire lock on stdout string: {e}"))?
        .clone();
    let stderr_string = stderr_str
        .lock()
        .map_err(|e| format!("Failed to acquire lock on stderr string: {e}"))?
        .clone();

    // Write combined output to log file
    let combined_output = format!("{}{}", stdout_string, stderr_string);
    match tokio::fs::File::create(log_file_path.clone()).await {
        Ok(mut file) => {
            if let Err(err) = file.write_all(combined_output.as_bytes()).await {
                return Err(format!(
                    "Failed to write to log file for recipe '{}' at '{}': {}",
                    recipe_name,
                    log_file_path.display(),
                    err
                ));
            };
        }
        Err(err) => {
            return Err(format!(
                "Failed to create log file for recipe '{}' at '{}': {}",
                recipe_name,
                log_file_path.display(),
                err
            ));
        }
    }

    Ok((stdout_string, stderr_string))
}

/// Prints a line to the console, prefixed with a colored recipe name.
fn println_recipe(line: &str, recipe_name: &str) {
    let color = name_to_term_color(recipe_name);
    let formatted_line = format!("[{}]: {}", style(&recipe_name).fg(color), line);
    println!("{formatted_line}");
}

// Integration tests have been moved to tests/integration/baker_tests.rs

// Cancellation is tested through the `bake` binary in tests/command_lifecycle_tests.rs. These
// tests pin the guards that no binary test can observe.
#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    /// A recipe `app:cmd` running `run`, whose cookbook lives in `dir`.
    fn recipe(dir: &TempDir, run: &str) -> Recipe {
        Recipe {
            name: "cmd".to_owned(),
            cookbook: "app".to_owned(),
            run: run.to_owned(),
            project_root: dir.path().to_path_buf(),
            config_path: dir.path().join("cookbook.yml"),
            ..Default::default()
        }
    }

    /// Runs `run` as a recipe through `commands`, in a task of `tasks`.
    fn start(commands: &Arc<Commands>, tasks: &mut JoinSet<RunStatus>, dir: &TempDir, run: &str) {
        let (commands, recipe) = (commands.clone(), recipe(dir, run));
        let log_file_path = dir.path().join("cmd.log");
        tasks.spawn(async move {
            let _ = commands
                .run(&recipe, log_file_path, &ToolConfig::default())
                .await;
            RunStatus::default()
        });
    }

    /// The pid a command wrote to `file` in `dir`, waiting up to 10 s for it.
    async fn pid_in(dir: &TempDir, file: &str) -> libc::pid_t {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let text = std::fs::read_to_string(dir.path().join(file)).unwrap_or_default();
            if let Ok(pid) = text.trim().parse() {
                return pid;
            }
            assert!(Instant::now() < deadline, "{file} not written within 10 s");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// Whether no process has id `pid`, not even an unreaped zombie.
    fn gone(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 sends nothing; kill only checks that `pid` exists.
        let exists = unsafe { libc::kill(pid, 0) } == 0;
        !exists && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH)
    }

    /// Kills process group `.0` when a test fails, so no command outlives it.
    struct KillOnPanic(libc::pid_t);

    impl Drop for KillOnPanic {
        fn drop(&mut self) {
            if std::thread::panicking() {
                signal_group(self.0, libc::SIGKILL);
            }
        }
    }

    #[tokio::test]
    async fn test_no_command_starts_once_the_run_is_cancelled() {
        let dir = TempDir::new().unwrap();
        let commands = Arc::new(Commands::new());
        commands.stop_starting();

        let result = commands
            .run(
                &recipe(&dir, "touch started"),
                dir.path().join("cmd.log"),
                &ToolConfig::default(),
            )
            .await;

        assert!(result.is_err(), "the command ran after the cancel");
        assert!(!dir.path().join("started").exists());
    }

    #[tokio::test]
    async fn test_cancel_returns_only_once_the_killed_command_is_reaped() {
        let dir = TempDir::new().unwrap();
        let commands = Arc::new(Commands::new());
        let mut tasks = JoinSet::new();
        // Ignores SIGTERM, so it is killed when the grace period ends. The pid is written
        // once the trap is set, so the cancel cannot come first.
        start(
            &commands,
            &mut tasks,
            &dir,
            "trap '' TERM; echo $$ > leader.pid; sleep 60",
        );
        let leader = pid_in(&dir, "leader.pid").await;
        let _cleanup = KillOnPanic(leader);

        cancel_level(&commands, &mut tasks).await;

        // An unreaped zombie still answers to its pid.
        assert!(
            gone(leader),
            "cancel returned before the command was reaped"
        );
    }

    #[tokio::test]
    async fn test_cancel_returns_only_once_a_child_outliving_its_command_is_gone() {
        let dir = TempDir::new().unwrap();
        let commands = Arc::new(Commands::new());
        let mut tasks = JoinSet::new();
        // The command exits on SIGTERM; its child, in the same group, ignores it and is
        // killed when the grace period ends.
        start(
            &commands,
            &mut tasks,
            &dir,
            "(trap '' TERM; exec sh -c 'echo $$ > child.pid; exec sleep 60') &\n\
             echo $$ > leader.pid\nwait",
        );
        let leader = pid_in(&dir, "leader.pid").await;
        let child = pid_in(&dir, "child.pid").await;
        let _cleanup = KillOnPanic(leader);

        cancel_level(&commands, &mut tasks).await;

        assert!(gone(child), "cancel returned before the child was gone");
    }

    #[tokio::test]
    async fn test_cancel_stops_commands_after_a_task_panicked_holding_the_registry() {
        let dir = TempDir::new().unwrap();
        let commands = Arc::new(Commands::new());
        let mut tasks = JoinSet::new();
        start(
            &commands,
            &mut tasks,
            &dir,
            "echo $$ > leader.pid; exec sleep 60",
        );
        let leader = pid_in(&dir, "leader.pid").await;
        let _cleanup = KillOnPanic(leader);
        let poisoner = commands.clone();
        let panicked = std::thread::spawn(move || {
            let _state = poisoner.state.lock();
            panic!("a recipe task panicked holding the registry");
        })
        .join();
        assert!(panicked.is_err() && commands.state.is_poisoned());

        cancel_level(&commands, &mut tasks).await;

        assert!(gone(leader), "the command outlived the cancel");
    }

    #[tokio::test]
    async fn test_cancel_gives_up_on_a_group_it_cannot_empty_after_two_grace_periods() {
        // A child this test never reaps stays a zombie in its own group, which no signal
        // empties: the case of a zombie whose parent left the group.
        let mut zombie = std::process::Command::new("true")
            .process_group(0)
            .spawn()
            .unwrap();
        let pgid = zombie.id() as libc::pid_t;
        let commands = Arc::new(Commands::new());
        commands.lock().groups.insert(pgid);

        let started = Instant::now();
        let cancelled = tokio::time::timeout(
            Duration::from_secs(15),
            cancel_level(&commands, &mut JoinSet::new()),
        )
        .await;
        let elapsed = started.elapsed();
        zombie.wait().unwrap();

        assert_eq!(
            cancelled.expect("cancel kept waiting for the group"),
            [pgid],
            "the group cancel could not stop"
        );
        assert!(
            elapsed >= Duration::from_secs(9),
            "cancel gave up after {elapsed:?}, before both grace periods ended"
        );
    }

    #[tokio::test]
    async fn test_cancel_waits_for_every_exit_report() {
        let commands = Arc::new(Commands::new());
        // A command whose process is gone but whose exit has not been reported yet. The id
        // is never signalled: it is not in `groups`.
        let pid = libc::pid_t::MAX;
        commands.lock().unreported.insert(pid);
        let mut tasks = JoinSet::new();
        let cancel = cancel_level(&commands, &mut tasks);
        tokio::pin!(cancel);

        let early = tokio::time::timeout(Duration::from_millis(200), &mut cancel).await;
        commands.lock().unreported.remove(&pid);
        let late = tokio::time::timeout(Duration::from_secs(1), &mut cancel).await;

        assert!(
            early.is_err(),
            "cancel returned before the exit was reported"
        );
        assert!(
            late.is_ok(),
            "cancel kept waiting after the exit was reported"
        );
    }

    #[tokio::test]
    async fn test_an_aborted_recipe_task_unregisters_its_group_but_not_its_unreported_exit() {
        let dir = TempDir::new().unwrap();
        let commands = Arc::new(Commands::new());
        let mut tasks = JoinSet::new();
        start(
            &commands,
            &mut tasks,
            &dir,
            "echo $$ > leader.pid; exec sleep 60",
        );
        let leader = pid_in(&dir, "leader.pid").await;
        let _cleanup = KillOnPanic(leader);

        // Dropping the task's future is what an abort and a panic unwinding through
        // `Commands::run` have in common.
        tasks.abort_all();
        while tasks.join_next().await.is_some() {}
        let (registered, unreported) = {
            let state = commands.lock();
            (
                state.groups.contains(&leader),
                state.unreported.contains(&leader),
            )
        };
        signal_group(leader, libc::SIGKILL);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !commands.all_exited() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        assert!(
            !registered,
            "the group stayed registered after its task ended"
        );
        assert!(
            unreported,
            "the exit was taken as reported while the command ran"
        );
        assert!(commands.all_exited(), "the exit was never reported");
    }
}
