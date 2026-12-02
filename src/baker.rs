use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    io::{IsTerminal, Write},
    os::unix::process::{CommandExt, ExitStatusExt},
    path::PathBuf,
    process::{ExitStatus, Stdio},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};

use anyhow::{anyhow, bail};
use console::{Color, style};
use indicatif::{MultiProgress, ProgressBar};
use log::debug;
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncWriteExt, BufReader},
    process::{ChildStderr, ChildStdout},
    signal::unix::{Signal, SignalKind, signal},
    task::{AbortHandle, JoinHandle, JoinSet},
    time::MissedTickBehavior,
};

use crate::{
    cache::{Cache, PendingHit, RestoredHit},
    execution_plan,
    machine::process::{Coordinator, Request, SharedLedger, Start},
    project::{
        BAKE_CPUS_ENV, BakeProject, CpuRequest, Recipe, RunStatus, Status, config::ToolConfig,
        hashing::RecipeHasher,
    },
};

/// Bakes a project by running all recipes and their dependencies.
///
/// Each execution level looks up every recipe in the cache at once and restores the hits
/// without holding any capacity. The misses, and the hits whose restore fails, start as the
/// process's [`Coordinator`] admits them, each with a CPU grant its command sees as
/// `BAKE_CPUS`. A command's cores come back as soon as it exits. While recipes are ready or
/// waiting, the coordinator also looks every [`POLL_INTERVAL`] for slots other bake processes
/// freed.
///
/// # Arguments
/// * `project` - An `Arc` wrapped `BakeProject` instance containing project configuration and recipes.
/// * `cache` - A `Cache` instance for recipe execution caching.
/// * `execution_plan` - A pre-computed execution plan containing the recipes to execute in dependency order.
/// * `show_plan` - Whether to show the full execution plan details.
/// * `process_capacity` - The most cores the grants of this process's running commands may
///   total, as worked out by [`ToolConfig::process_capacity`]; at least 1 is used.
/// * `shared_ledger` - This process's place in the machine ledger shared by the bake processes
///   of this OS user, or `None` to take no machine slots and run within `process_capacity`
///   alone. The run leaves the shared ledger when it ends.
///
pub async fn bake(
    project: Arc<BakeProject>,
    cache: Cache,
    execution_plan: Vec<Vec<Recipe>>,
    show_plan: bool,
    process_capacity: usize,
    shared_ledger: Option<SharedLedger>,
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

    let capacity = u32::try_from(process_capacity).unwrap_or(u32::MAX).max(1);

    // Display parallel execution settings in verbose mode
    if project.config.verbose {
        let available_parallelism = std::thread::available_parallelism().unwrap().get();
        println!(
            "🔧 Parallel Execution: {} threads (system: {}, reserved: {}, effective: {})",
            capacity,
            available_parallelism,
            project.config.reserved_threads,
            project.config.effective_max_parallel()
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
    let machine_limit = shared_ledger.as_ref().map(|shared| shared.machine_limit);
    let requests = size_requests(
        &execution_plan,
        capacity,
        machine_limit,
        project.config.verbose,
    )?;

    let multi_progress = MultiProgress::new();
    let mut execution_results: BTreeMap<String, RunStatus> = BTreeMap::new();
    let (ended_tx, mut ended) = mpsc::unbounded_channel();
    let baking = Baking {
        project: project.clone(),
        cache: Arc::new(cache),
        recipe_hashes: Arc::new(recipe_hashes),
        commands: Arc::new(Commands::new(ended_tx)),
    };
    let commands = &baking.commands;
    let coordinator = match shared_ledger {
        Some(shared_ledger) => Coordinator::shared(capacity, shared_ledger),
        None => Coordinator::new(capacity),
    };
    // Spinners show which recipes wait for machine slots; without them, one line says so.
    let wait_notice = project.config.verbose || multi_progress.is_hidden();
    let mut coordinator =
        CoordinatorThread::spawn(coordinator, multi_progress.clone(), wait_notice)?;
    let mut poll = tokio::time::interval(POLL_INTERVAL);
    poll.set_missed_tick_behavior(MissedTickBehavior::Delay);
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

        // Lookups, restores and commands of this level, each in a task of its own.
        let mut tasks = JoinSet::new();
        let mut level = BTreeMap::new();
        let mut misses = Vec::new();
        for recipe in level_recipes {
            let recipe_fqn = recipe.full_name();
            let progress_bar = (!project.config.verbose).then(|| {
                multi_progress.add(
                    ProgressBar::new_spinner()
                        .with_message(format!("Baking recipe {recipe_fqn}...")),
                )
            });
            if recipe.cache.is_some() {
                baking.look_up(&mut tasks, recipe_fqn.clone());
            } else {
                misses.push(requests[&recipe_fqn].clone());
            }
            level.insert(
                recipe_fqn,
                LevelRecipe {
                    recipe,
                    progress_bar,
                },
            );
        }
        let awaiting = tasks.len();
        let starts = coordinator
            .send(move |coordinator| coordinator.start_level(awaiting, misses))
            .await;
        baking.start(&mut tasks, &level, starts, &coordinator.waiting);

        let mut level_failed_due_to_error_or_panic = false;
        // Written only once the level's commands are no longer running.
        let mut task_panics = Vec::new();
        loop {
            // The level ends once every task has finished and every command's end is taken.
            let level_done = tasks.is_empty() && coordinator.idle;
            if level_done || (level_failed_due_to_error_or_panic && project.config.fast_fail) {
                break;
            }
            tokio::select! {
                biased;
                // Prefer a cancel signal over everything else.
                _ = cancel_requested(&mut interrupt, &mut terminate) => {
                    let unstopped = cancel_run(&mut coordinator, commands, &mut tasks).await;
                    finish_cancelled(&level);
                    // Ignores a failed write: bake exits non-zero either way.
                    let _ = writeln!(std::io::stdout(), "Cancel requested, stopped running recipes.");
                    report_level_problems(&task_panics, &unstopped);
                    bail!("Bake process cancelled by user.");
                },
                // Then a command's end, which may come long before its output ends.
                Some(end) = ended.recv() => match end.exit_code {
                    Some(code) if code != 0 && project.config.fast_fail => {
                        // Its task is aborted by the cancel before it can record this.
                        if let Some(pb) = level.get(&end.recipe).and_then(|entry| entry.progress_bar.as_ref()) {
                            pb.finish_with_message(format!(
                                "Baking recipe {}... {}",
                                end.recipe,
                                console::style("✗").red()
                            ));
                        }
                        execution_results.insert(end.recipe.clone(), RunStatus {
                            status: Status::Error,
                            output: format!("Recipe {} failed with exit code {}", end.recipe, code),
                        });
                        overall_success = false;
                        level_failed_due_to_error_or_panic = true;
                    }
                    _ => {
                        let starts = coordinator
                            .send(move |coordinator| coordinator.ended(&end.recipe))
                            .await;
                        baking.start(&mut tasks, &level, starts, &coordinator.waiting);
                    }
                },
                // Then the next finished task.
                Some(joined) = tasks.join_next() => match joined {
                    Ok(Step::Answered { recipe, hit: Some(pending) }) => {
                        let progress_bar = level[&recipe].progress_bar.clone();
                        baking.restore(&mut tasks, recipe, pending, progress_bar);
                        let starts = coordinator
                            .send(|coordinator| coordinator.answered(None))
                            .await;
                        baking.start(&mut tasks, &level, starts, &coordinator.waiting);
                    }
                    Ok(Step::Answered { recipe, hit: None }) => {
                        debug!("Cache miss for recipe: {recipe}. Proceeding with execution.");
                        let miss = requests[&recipe].clone();
                        let starts = coordinator
                            .send(move |coordinator| coordinator.answered(Some(miss)))
                            .await;
                        baking.start(&mut tasks, &level, starts, &coordinator.waiting);
                    }
                    Ok(Step::Restored { recipe, restored: Ok(_) }) => {
                        execution_results.insert(recipe, RunStatus {
                            status: Status::Done,
                            output: String::new(),
                        });
                    }
                    Ok(Step::Restored { recipe, restored: Err(e) }) => {
                        debug!("Cache check error for recipe {recipe}: {e}. Proceeding with execution.");
                        let late_miss = requests[&recipe].clone();
                        let starts = coordinator
                            .send(move |coordinator| coordinator.restore_failed(late_miss))
                            .await;
                        baking.start(&mut tasks, &level, starts, &coordinator.waiting);
                    }
                    Ok(Step::Ran { recipe, status }) => {
                        debug!("Recipe finished: {status:?}");
                        if status.status == Status::Error {
                            overall_success = false;
                            level_failed_due_to_error_or_panic = true;
                        }
                        execution_results.insert(recipe, status);
                    }
                    Err(join_err) => {
                        debug!("Task join error: {join_err:?}");
                        if !join_err.is_cancelled() {
                            overall_success = false;
                            level_failed_due_to_error_or_panic = true;
                            task_panics.push(format!("A baking task panicked: {join_err}"));
                        }
                    }
                },
                // Last, while recipes are ready or waiting or a released grant is still in the
                // ledger, a look for slots that other bake processes freed.
                _ = poll.tick(), if coordinator.has_work_for_polls => {
                    let starts = coordinator.send(Coordinator::poll).await;
                    baking.start(&mut tasks, &level, starts, &coordinator.waiting);
                },
            }
        }
        debug!("Finished processing level {level_idx} tasks.");

        // Centralized fast-fail bail for the current level.
        let fast_failed = project.config.fast_fail && !overall_success;
        let unstopped = if fast_failed {
            let unstopped = cancel_run(&mut coordinator, commands, &mut tasks).await;
            finish_cancelled(&level);
            unstopped
        } else {
            Vec::new()
        };
        report_level_problems(&task_panics, &unstopped);
        if fast_failed {
            commands.report_cpu_grants();
            coordinator.report_waited();
            handle_fast_fail_for_level(&execution_results, level_idx)?;
        }
    }

    coordinator.send(leave).await;
    commands.report_cpu_grants();
    coordinator.report_waited();
    // Final error reporting based on execution_results.
    process_final_results(&execution_results, overall_success)?;

    Ok(())
}

/// How often a process with recipes ready or waiting to start, or with a released grant still
/// in the ledger, runs a ledger transaction, to see slots that other bake processes freed.
const POLL_INTERVAL: Duration = Duration::from_millis(200);

/// Work for the coordinator's thread.
type CoordinatorJob = Box<dyn FnOnce(&mut Coordinator) + Send>;

/// What the coordinator's thread answers to an event.
struct CoordinatorReply {
    starts: Vec<Start>,
    idle: bool,
    has_work_for_polls: bool,
    waiting: BTreeSet<String>,
    warning: Option<String>,
}

/// The run's [`Coordinator`], on a thread of its own: a ledger transaction can wait up to the
/// ledger's busy timeout for another process's, which must never hold up a Tokio worker. The
/// level loop sends the coordinator each event and awaits the recipes it admits.
struct CoordinatorThread {
    jobs: std::sync::mpsc::Sender<CoordinatorJob>,
    /// Whether no recipe awaited an answer, waited to start or ran after the last event.
    idle: bool,
    /// Whether a poll had work to do after the last event.
    has_work_for_polls: bool,
    /// The recipes waiting for machine slots after the last event.
    waiting: BTreeSet<String>,
    /// Since when a recipe of the run has been waiting for machine slots, while one is.
    waiting_since: Option<Instant>,
    /// How long at least one recipe of the run waited for machine slots, once one has.
    waited: Option<Duration>,
    /// Whether the first wait of the run prints a line saying so, which it does once.
    wait_notice: bool,
    progress: MultiProgress,
}

impl CoordinatorThread {
    /// Starts the thread, which ends, dropping the coordinator, once this is dropped.
    fn spawn(
        mut coordinator: Coordinator,
        progress: MultiProgress,
        wait_notice: bool,
    ) -> std::io::Result<Self> {
        let (jobs, received) = std::sync::mpsc::channel::<CoordinatorJob>();
        std::thread::Builder::new()
            .name("machine-ledger".to_owned())
            .spawn(move || {
                for job in received {
                    job(&mut coordinator);
                }
            })?;
        Ok(CoordinatorThread {
            jobs,
            idle: true,
            has_work_for_polls: false,
            waiting: BTreeSet::new(),
            waiting_since: None,
            waited: None,
            wait_notice,
            progress,
        })
    }

    /// Runs `event` on the coordinator and returns the recipes it admitted. Prints the
    /// coordinator's warning about a lost machine ledger above the progress bars.
    async fn send(
        &mut self,
        event: impl FnOnce(&mut Coordinator) -> Vec<Start> + Send + 'static,
    ) -> Vec<Start> {
        let (starts, warning) = self.send_holding_warning(event).await;
        if let Some(warning) = warning {
            self.warn(&warning);
        }
        starts
    }

    /// Runs `event` like [`Self::send`], but hands back the coordinator's warning instead of
    /// printing it.
    async fn send_holding_warning(
        &mut self,
        event: impl FnOnce(&mut Coordinator) -> Vec<Start> + Send + 'static,
    ) -> (Vec<Start>, Option<String>) {
        let (reply_tx, reply) = oneshot::channel();
        let job: CoordinatorJob = Box::new(move |coordinator| {
            let starts = event(coordinator);
            // The run may have stopped waiting; nothing reads the reply then.
            let _ = reply_tx.send(CoordinatorReply {
                starts,
                idle: coordinator.is_idle(),
                has_work_for_polls: coordinator.has_work_for_polls(),
                waiting: coordinator.waiting_recipes(),
                warning: coordinator.take_warning(),
            });
        });
        let reply = match self.jobs.send(job) {
            Ok(()) => reply.await.ok(),
            Err(_) => None,
        }
        .expect("the coordinator's thread ended while the run uses it");
        self.idle = reply.idle;
        self.has_work_for_polls = reply.has_work_for_polls;
        self.note_waiting(reply.waiting);
        (reply.starts, reply.warning)
    }

    /// Takes the recipes waiting for machine slots after an event. The time from one event to
    /// the next counts as waited when a recipe was waiting after the first, however many were.
    /// The run's first wait prints the notice, when it prints one.
    fn note_waiting(&mut self, waiting: BTreeSet<String>) {
        let now = Instant::now();
        if let Some(since) = self.waiting_since.take() {
            *self.waited.get_or_insert_default() += now - since;
        }
        if !waiting.is_empty() {
            self.waiting_since = Some(now);
            if self.waited.is_none() && self.wait_notice {
                self.progress.suspend(|| {
                    let _ = writeln!(
                        std::io::stdout(),
                        "Waiting for machine slots held by other bake processes..."
                    );
                });
            }
            self.waited.get_or_insert_default();
        }
        self.waiting = waiting;
    }

    /// Prints how long the run waited for machine slots, when it did. Ignores a failed write.
    fn report_waited(&self) {
        if let Some(waited) = self.waited {
            let _ = writeln!(
                std::io::stdout(),
                "Waited {:.1}s for machine slots",
                waited.as_secs_f64()
            );
        }
    }

    /// Prints a warning above the progress bars. Ignores a failed write, like the run's other
    /// reports.
    fn warn(&self, warning: &str) {
        self.progress.suspend(|| {
            let _ = writeln!(std::io::stderr(), "{warning}");
        });
    }
}

/// Cancels the run, on SIGINT, SIGTERM or a fast-fail: withdraws the coordinator's waiting and
/// ready recipes, stops the level's commands with [`cancel_level`], then leaves the machine
/// ledger. A warning that the withdrawal lost the ledger is printed only once the commands are
/// stopped, since a write to a standard error nobody reads would hold that up. Returns the
/// process groups the cancel could not empty.
async fn cancel_run<T: 'static>(
    coordinator: &mut CoordinatorThread,
    commands: &Commands,
    tasks: &mut JoinSet<T>,
) -> Vec<libc::pid_t> {
    let (_, warning) = coordinator
        .send_holding_warning(|coordinator| {
            coordinator.cancel();
            Vec::new()
        })
        .await;
    let unstopped = cancel_level(commands, tasks).await;
    if let Some(warning) = warning {
        coordinator.warn(&warning);
    }
    coordinator.send(leave).await;
    unstopped
}

/// Leaves the shared machine ledger, once no command of the run is running any more.
fn leave(coordinator: &mut Coordinator) -> Vec<Start> {
    coordinator.leave();
    Vec::new()
}

/// Sizes every recipe's CPU request to `capacity`, the most cores one recipe of the process
/// may be granted, and to `machine_limit` when the process takes machine slots.
///
/// A missing ceiling becomes `capacity`, and a ceiling above it is lowered to it. A floor
/// above `capacity` or `machine_limit` is lowered to the lower of them. The ceiling keeps what
/// the capacity allows above the machine limit, which only idle admission can grant. A request
/// is fixed when its floor equals its ceiling lowered to the machine limit too, since nothing
/// else is left for sibling recipes to share. In verbose mode, prints each recipe whose floor
/// was lowered, with its declared floor and the floor used.
fn size_requests(
    execution_plan: &[Vec<Recipe>],
    capacity: u32,
    machine_limit: Option<u32>,
    verbose: bool,
) -> anyhow::Result<BTreeMap<String, Request>> {
    let cap = capacity as usize;
    // The most cores one recipe is granted within the machine limit.
    let most = machine_limit.map_or(cap, |limit| cap.min(limit as usize));
    // Sized values are at most the capacity, so they fit.
    let cores = |n: usize| u32::try_from(n).expect("sized to at most the capacity");
    let mut requests = BTreeMap::new();
    for recipe in execution_plan.iter().flatten() {
        let recipe_fqn = recipe.full_name();
        let declared = CpuRequest::parse(recipe.cpus.as_ref())
            .map_err(|err| anyhow!("Recipe '{recipe_fqn}' has an invalid cpus value: {err}"))?;
        let sized = declared.with_ceiling(cap).clamped(cap);
        let floor = sized.floor.min(most);
        let ceiling = sized.ceiling.unwrap_or(cap);
        if verbose && floor < declared.floor {
            println_recipe(
                &format!(
                    "CPU floor {} lowered to {} to fit the cores this process may grant",
                    declared.floor, floor
                ),
                &recipe_fqn,
            );
        }
        let request = Request {
            recipe: recipe_fqn.clone(),
            floor: cores(floor),
            ceiling: cores(ceiling),
            fixed: floor == ceiling.min(most),
        };
        requests.insert(recipe_fqn, request);
    }
    Ok(requests)
}

/// A recipe of the level being baked, with its progress bar when not in verbose mode.
struct LevelRecipe {
    recipe: Recipe,
    progress_bar: Option<ProgressBar>,
}

/// What a task of a level hands back to the level loop.
enum Step {
    /// The cache answered for `recipe`: a hit to restore, or `None` for a miss.
    Answered {
        recipe: String,
        hit: Option<PendingHit>,
    },
    /// Restoring `recipe`'s hit ended.
    Restored {
        recipe: String,
        restored: anyhow::Result<RestoredHit>,
    },
    /// `recipe`'s command ran, or could not start, and a successful result was cached.
    Ran { recipe: String, status: RunStatus },
}

/// What the tasks of a run share.
#[derive(Clone)]
struct Baking {
    project: Arc<BakeProject>,
    cache: Arc<Cache>,
    recipe_hashes: Arc<BTreeMap<String, String>>,
    commands: Arc<Commands>,
}

impl Baking {
    fn action_key(&self, recipe_fqn: &str) -> String {
        self.recipe_hashes
            .get(recipe_fqn)
            .expect("Recipe hash should have been computed")
            .clone()
    }

    /// Looks `recipe_fqn` up in the cache, in a task of `tasks`.
    fn look_up(&self, tasks: &mut JoinSet<Step>, recipe_fqn: String) {
        let (cache, action_key) = (self.cache.clone(), self.action_key(&recipe_fqn));
        tasks.spawn(async move {
            let hit = cache.lookup(&action_key, &recipe_fqn).await;
            Step::Answered {
                recipe: recipe_fqn,
                hit,
            }
        });
    }

    /// Restores a hit for `recipe_fqn`, in a task of `tasks`, and reports it once restored.
    /// The report is written by the task, not the level loop, and a failed write is ignored,
    /// so neither a closed nor a stalled standard output holds up stopping the commands.
    fn restore(
        &self,
        tasks: &mut JoinSet<Step>,
        recipe_fqn: String,
        pending: PendingHit,
        progress_bar: Option<ProgressBar>,
    ) {
        let (cache, verbose) = (self.cache.clone(), self.project.config.verbose);
        tasks.spawn(async move {
            let restored = cache.restore(pending).await;
            if restored.is_ok() {
                if let Some(pb) = progress_bar.as_ref() {
                    pb.finish_with_message(format!(
                        "Baking recipe {}... {} (cached)",
                        recipe_fqn,
                        console::style("✓").green()
                    ));
                } else if verbose {
                    let _ = writeln!(
                        std::io::stdout().lock(),
                        "{}: {} (cached)",
                        recipe_fqn,
                        console::style("✓").green()
                    );
                }
            }
            Step::Restored {
                restored,
                recipe: recipe_fqn,
            }
        });
    }

    /// Shows which recipes of the level are `waiting` for machine slots, then runs each
    /// admitted recipe's command with its grant, each in a task of `tasks`.
    fn start(
        &self,
        tasks: &mut JoinSet<Step>,
        level: &BTreeMap<String, LevelRecipe>,
        starts: Vec<Start>,
        waiting: &BTreeSet<String>,
    ) {
        show_waiting(level, waiting);
        for Start { recipe, cores } in starts {
            let entry = &level[&recipe];
            let (baking, recipe_to_run) = (self.clone(), entry.recipe.clone());
            let progress_bar = entry.progress_bar.clone();
            tasks.spawn(async move {
                let status =
                    manage_single_recipe_execution(recipe_to_run, cores, baking, progress_bar)
                        .await;
                Step::Ran { recipe, status }
            });
        }
    }
}

/// Sets the spinner of each recipe of `level` that is `waiting` for machine slots to say so,
/// and returns the spinner of each recipe that stopped waiting to its plain text.
fn show_waiting(level: &BTreeMap<String, LevelRecipe>, waiting: &BTreeSet<String>) {
    for (recipe_fqn, entry) in level {
        let Some(pb) = entry.progress_bar.as_ref() else {
            continue;
        };
        let waiting_text = format!("Baking recipe {recipe_fqn}... (waiting for machine slots)");
        if waiting.contains(recipe_fqn) {
            pb.set_message(waiting_text);
        } else if pb.message() == waiting_text {
            pb.set_message(format!("Baking recipe {recipe_fqn}..."));
        }
    }
}

/// Marks the progress bar of every recipe of a cancelled level that had not finished.
fn finish_cancelled(level: &BTreeMap<String, LevelRecipe>) {
    for (recipe_fqn, entry) in level {
        if let Some(pb) = entry.progress_bar.as_ref().filter(|pb| !pb.is_finished()) {
            pb.finish_with_message(format!(
                "Baking recipe {}... {} (cancelled)",
                recipe_fqn,
                style("∅").yellow()
            ));
        }
    }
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
/// reported, so no reaper thread outlives bake, and once every command's log file is written,
/// waiting up to another [`CANCEL_GRACE`] for that.
///
/// Writes nothing, so a stalled reader of bake's output cannot hold up stopping the commands;
/// the caller reports once this returns.
async fn cancel_level<T: 'static>(commands: &Commands, tasks: &mut JoinSet<T>) -> Vec<libc::pid_t> {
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

    // With the groups emptied, each command's output ends and its log file is written, by a
    // task that outlives the aborted recipe task. Only a group bake could not stop may still
    // hold the output open.
    let deadline = Instant::now() + CANCEL_GRACE;
    while !commands.all_logged() && Instant::now() < deadline {
        tokio::time::sleep(CANCEL_POLL_INTERVAL).await;
    }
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
    /// Tells the level loop that a recipe's command ended, as soon as it is known.
    ended: mpsc::UnboundedSender<CommandEnded>,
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
    /// The task that drains each started command's output and writes its log file. A cancel
    /// waits for these to finish.
    outputs: Vec<AbortHandle>,
    /// The CPU grant, and the average cores used or `None` when unknown, of each recipe whose
    /// command ran with a grant above 1.
    cpu_grants: BTreeMap<String, (u32, Option<f64>)>,
}

/// The end of a recipe's command, as the level loop is told of it.
#[derive(Debug)]
struct CommandEnded {
    recipe: String,
    /// The exit code, -1 when a signal ended the command, or `None` when the command did not
    /// start or its exit could not be read.
    exit_code: Option<i32>,
}

/// Reports a recipe's command as ended, with no exit code, when dropped while it still holds
/// the recipe's name: the command was refused or failed to spawn, or a panic unwound through
/// [`Commands::run`] before the command's exit could be reported.
struct EndUnlessStarted<'a> {
    commands: &'a Commands,
    recipe: Option<String>,
}

impl Drop for EndUnlessStarted<'_> {
    fn drop(&mut self) {
        if let Some(recipe) = self.recipe.take() {
            // The level loop is gone once the run is over; nothing waits for this then.
            let _ = self.commands.ended.send(CommandEnded {
                recipe,
                exit_code: None,
            });
        }
    }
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
    fn new(ended: mpsc::UnboundedSender<CommandEnded>) -> Self {
        Commands {
            state: Mutex::default(),
            ended,
        }
    }

    /// Locks the registry, even after a recipe task panicked while holding it, so that a panic
    /// cannot stop a cancel or the recording of an exit. Every critical section leaves the
    /// registry consistent: a panic while spawning happens before the command starts, and
    /// every other section is a single insert, update or removal.
    fn lock(&self) -> MutexGuard<'_, CommandsState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Runs a recipe's command like [`run_recipe`] with a grant of `cpus` cores, tracking its
    /// process group so that [`cancel_level`] can stop it. Refuses to start the command once
    /// the run is cancelled. The level loop is told the command ended as soon as it exits,
    /// before its output is drained, or as soon as it fails to start.
    async fn run(
        self: &Arc<Self>,
        recipe: &Recipe,
        log_file_path: PathBuf,
        config: &ToolConfig,
        cpus: u32,
    ) -> Result<RecipeRunResult, String> {
        let mut end_unless_started = EndUnlessStarted {
            commands: self,
            recipe: Some(recipe.full_name()),
        };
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
            let running = spawn_recipe(recipe, log_file_path, config, cpus)?;
            state.groups.insert(running.pid);
            state.unreported.insert(running.pid);
            state.outputs.retain(|output| !output.is_finished());
            state.outputs.push(running.output.abort_handle());
            running
        };
        let (pgid, started) = (running.pid, running.started);
        let _registered = Registered {
            commands: self,
            pgid,
        };

        // The exit report is forwarded by a task of its own, which records it and tells the
        // level loop even when a cancel aborts this recipe's task.
        let (exit_tx, exit) = oneshot::channel();
        let reaped = std::mem::replace(&mut running.exit, exit);
        let commands = Arc::clone(self);
        let recipe_fqn = end_unless_started.recipe.take();
        tokio::spawn(async move {
            let reported = reaped
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)));
            {
                let mut state = commands.lock();
                if cpus > 1
                    && let Some(recipe) = recipe_fqn.as_ref()
                {
                    // CPU time over wall time to the exit, not to the end of the output.
                    let used = reported.as_ref().ok().and_then(|exit| {
                        let wall = exit.exited.saturating_duration_since(started);
                        (!wall.is_zero()).then(|| exit.cpu_time.as_secs_f64() / wall.as_secs_f64())
                    });
                    state.cpu_grants.insert(recipe.clone(), (cpus, used));
                }
                state.unreported.remove(&pgid);
            }
            let exit_code = reported
                .as_ref()
                .ok()
                .map(|exit| exit.status.code().unwrap_or(-1));
            if let Some(recipe) = recipe_fqn {
                // The level loop is gone once the run is over; nothing waits for this then.
                let _ = commands.ended.send(CommandEnded { recipe, exit_code });
            }
            // The recipe's task may be gone; the exit is recorded above either way.
            let _ = exit_tx.send(reported);
        });

        wait_recipe(recipe, running, config).await
    }

    /// Refuses every later start and returns the process groups of the commands whose
    /// recipes are in progress.
    fn stop_starting(&self) -> Vec<libc::pid_t> {
        let mut state = self.lock();
        state.cancelled = true;
        state.groups.iter().copied().collect()
    }

    /// Prints the CPU grant and the cores used of each recipe whose command ran with a grant
    /// above 1, and nothing when there is none. A failed write is ignored.
    fn report_cpu_grants(&self) {
        if let Some(table) = cpu_grants_table(&self.lock().cpu_grants) {
            let _ = write!(std::io::stdout().lock(), "{table}");
        }
    }

    /// Whether the exit of every command the run started has been reported.
    fn all_exited(&self) -> bool {
        self.lock().unreported.is_empty()
    }

    /// Whether the output of every command the run started has been drained and logged.
    fn all_logged(&self) -> bool {
        self.lock()
            .outputs
            .iter()
            .all(|output| output.is_finished())
    }
}

/// The table of CPU grants and average cores used, one line per recipe, or `None` when
/// `cpu_grants` is empty.
fn cpu_grants_table(cpu_grants: &BTreeMap<String, (u32, Option<f64>)>) -> Option<String> {
    let width = cpu_grants.keys().map(String::len).max()?;
    let mut table = "CPU grants:\n".to_owned();
    for (recipe, (granted, used)) in cpu_grants {
        let used = used.map_or_else(|| "unknown".to_owned(), |used| format!("{used:.1}"));
        table += &format!("  {recipe:<width$}   granted {granted}   used {used}\n");
    }
    Some(table)
}

/// Handles fast-fail logic for a specific level
fn handle_fast_fail_for_level(
    execution_results: &BTreeMap<String, RunStatus>,
    level_idx: usize,
) -> anyhow::Result<()> {
    let failed_recipe_msgs: Vec<String> = execution_results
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
    execution_results: &BTreeMap<String, RunStatus>,
    overall_success: bool,
) -> anyhow::Result<()> {
    if !overall_success {
        let final_errors: Vec<String> = execution_results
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

/// Runs an admitted recipe's command with a CPU grant of `cpus` cores, then stores the result
/// of a successful run in the cache.
///
/// The cores come back when the command exits, through the level loop, so the upload after
/// a successful run holds none: it is network-bound, the cache already bounds its own
/// transfer concurrency, and holding cores during a slow upload would starve recipes that are
/// ready to run.
async fn manage_single_recipe_execution(
    recipe_to_run: Recipe,
    cpus: u32,
    baking: Baking,
    progress_bar: Option<ProgressBar>,
) -> RunStatus {
    let Baking {
        project,
        cache,
        commands,
        ..
    } = &baking;
    let recipe_fqn = recipe_to_run.full_name();
    let mut run_status = RunStatus {
        status: Status::Running,
        output: String::new(),
    };
    if let Some(pb) = progress_bar.as_ref() {
        pb.set_message(format!("Baking recipe {recipe_fqn}... (running)"));
    }
    let run_result = commands
        .run(
            &recipe_to_run,
            project.get_recipe_log_path(&recipe_fqn),
            &project.config,
            cpus,
        )
        .await
        .and_then(|result| {
            if result.exit_code == 0 {
                Ok(result)
            } else {
                Err(format!(
                    "Recipe {} failed with exit code {}",
                    recipe_fqn, result.exit_code
                ))
            }
        });
    match run_result {
        Ok(result) => {
            run_status.status = Status::Done;
            if let Some(ref cache_config) = recipe_to_run.cache {
                // Resolve output paths relative to the cookbook directory.
                let base_dir = recipe_to_run
                    .config_path
                    .parent()
                    .unwrap_or_else(|| std::path::Path::new("."));
                let output_paths: Vec<PathBuf> = cache_config
                    .outputs
                    .iter()
                    .map(|output| base_dir.join(output))
                    .collect();

                if let Err(e) = cache
                    .put(
                        &baking.action_key(&recipe_fqn),
                        &recipe_fqn,
                        &output_paths,
                        &result.stdout,
                        &result.stderr,
                        result.exit_code,
                    )
                    .await
                {
                    let err_msg = format!("Cache store error for {recipe_fqn}: {e}");
                    if let Some(pb) = progress_bar.as_ref() {
                        pb.println(&err_msg);
                    } else {
                        println!("{err_msg}");
                    }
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
            run_status.output = e;
            if let Some(pb) = progress_bar.as_ref() {
                pb.finish_with_message(format!(
                    "Baking recipe {}... {}",
                    recipe_fqn,
                    console::style("✗").red()
                ));
            }
        }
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
/// * `cpus` - The recipe's CPU grant, which the command sees as `BAKE_CPUS`.
pub fn spawn_recipe(
    recipe: &Recipe,
    log_file_path: PathBuf,
    config: &ToolConfig,
    cpus: u32,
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
    // Set last, so it replaces an inherited value and one the recipe lists in its environment.
    run_cmd.env(BAKE_CPUS_ENV, cpus.to_string());
    let stdin = if std::io::stdin().is_terminal() {
        Stdio::null()
    } else {
        Stdio::inherit()
    };

    debug!("Spawning command for recipe: {}", recipe.full_name());
    if config.verbose {
        println_recipe(
            "============== Started baking recipe ==============",
            &recipe.full_name(),
        )
    }
    let started = Instant::now();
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
/// * `cpus` - The recipe's CPU grant, which the command sees as `BAKE_CPUS`.
pub async fn run_recipe(
    recipe: &Recipe,
    log_file_path: PathBuf,
    config: &ToolConfig,
    cpus: u32,
) -> Result<RecipeRunResult, String> {
    let running = spawn_recipe(recipe, log_file_path, config, cpus)?;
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
    use crate::machine::{idle::Measurement, ledger::Handle};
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

    /// The request `size_requests` makes of a recipe declaring `cpus`, for a process of
    /// `capacity` under `machine_limit`.
    fn sized(cpus: &str, capacity: u32, machine_limit: Option<u32>) -> Request {
        let dir = TempDir::new().unwrap();
        let recipe = Recipe {
            cpus: Some(serde_yaml::from_str(cpus).unwrap()),
            ..recipe(&dir, "true")
        };
        size_requests(&[vec![recipe]], capacity, machine_limit, false).unwrap()["app:cmd"].clone()
    }

    // As (floor, ceiling, fixed), for a process of capacity 8.
    #[test_case::test_case("{min: 2, max: 4}", Some(2), (2, 4, true) ; "a range keeps the ceiling the capacity allows above the limit")]
    #[test_case::test_case("6", Some(4), (4, 6, true) ; "a floor above the limit is lowered to it and stays fixed")]
    #[test_case::test_case("{min: 6}", Some(4), (4, 8, true) ; "a range whose floor reaches the limit is fixed")]
    #[test_case::test_case("{min: 2, max: 12}", Some(4), (2, 8, false) ; "a ceiling above the capacity is lowered to it")]
    #[test_case::test_case("{min: 9}", None, (8, 8, true) ; "a floor above the capacity is lowered to it")]
    #[test_case::test_case("{min: 1, max: 9}", None, (1, 8, false) ; "without a limit the capacity alone bounds a range")]
    #[test_case::test_case("null", Some(4), (1, 1, true) ; "no request is one core")]
    fn test_size_requests_lowers_floors_to_the_limit_and_ceilings_to_the_capacity(
        cpus: &str,
        machine_limit: Option<u32>,
        (floor, ceiling, fixed): (u32, u32, bool),
    ) {
        let request = sized(cpus, 8, machine_limit);

        assert_eq!(
            (request.floor, request.ceiling, request.fixed),
            (floor, ceiling, fixed)
        );
    }

    #[test]
    fn test_a_request_sized_under_a_lower_limit_takes_idle_cores_up_to_its_ceiling() {
        // Limit 2 and factor 2.0, with one core granted elsewhere: a request of 2 to 4 in a
        // process of capacity 4 measured with 3 idle cores takes all 3 by idle admission.
        let request = sized("{min: 2, max: 4}", 4, Some(2));
        let dir = TempDir::new().unwrap();
        let mut other = Handle::open(dir.path(), 2, 2.0, 9).unwrap();
        other.transact(|tx| tx.add_grant("build", 1)).unwrap();
        let mut own = Handle::open(dir.path(), 2, 2.0, 4).unwrap();

        let admitted = own
            .transact(|tx| {
                tx.add_waiter(&request.recipe, request.floor, request.ceiling)?;
                tx.admit(Some(Measurement {
                    idle_cores: 3,
                    window_began_ms: 1,
                }))
            })
            .unwrap();

        let granted: Vec<(u32, bool)> = admitted
            .iter()
            .map(|admission| (admission.cores, admission.by_idle))
            .collect();
        assert_eq!(granted, [(3, true)]);
    }

    #[test]
    fn test_show_waiting_marks_waiting_recipes_and_restores_those_that_stop_waiting() {
        let dir = TempDir::new().unwrap();
        let level: BTreeMap<String, LevelRecipe> = ["app:a", "app:b", "app:c"]
            .into_iter()
            .map(|name| {
                let bar = ProgressBar::hidden().with_message(format!("Baking recipe {name}..."));
                let entry = LevelRecipe {
                    recipe: recipe(&dir, "true"),
                    progress_bar: Some(bar),
                };
                (name.to_owned(), entry)
            })
            .collect();
        let message = |name: &str| level[name].progress_bar.as_ref().unwrap().message();
        // "app:c" runs, so its text is its own.
        level["app:c"]
            .progress_bar
            .as_ref()
            .unwrap()
            .set_message("Baking recipe app:c... (running)");

        show_waiting(
            &level,
            &BTreeSet::from(["app:a".to_owned(), "app:b".to_owned()]),
        );
        assert_eq!(
            message("app:a"),
            "Baking recipe app:a... (waiting for machine slots)"
        );
        assert_eq!(
            message("app:b"),
            "Baking recipe app:b... (waiting for machine slots)"
        );

        // "app:b" left the waiters without starting.
        show_waiting(&level, &BTreeSet::from(["app:a".to_owned()]));
        assert_eq!(
            message("app:a"),
            "Baking recipe app:a... (waiting for machine slots)"
        );
        assert_eq!(message("app:b"), "Baking recipe app:b...");
        assert_eq!(message("app:c"), "Baking recipe app:c... (running)");
    }

    #[test_case::test_case(&[], None ; "no grant above 1")]
    #[test_case::test_case(
        &[("app:test", 2, Some(1.96)), ("app:build", 12, None)],
        Some("CPU grants:\n  app:build   granted 12   used unknown\n  app:test    granted 2   used 2.0\n")
        ; "used or unknown, by recipe name"
    )]
    fn test_cpu_grants_table(rows: &[(&str, u32, Option<f64>)], expected: Option<&str>) {
        let cpu_grants = rows
            .iter()
            .map(|&(recipe, granted, used)| (recipe.to_owned(), (granted, used)))
            .collect();
        assert_eq!(cpu_grants_table(&cpu_grants).as_deref(), expected);
    }

    /// A command registry whose end reports nobody reads.
    fn commands() -> Arc<Commands> {
        Arc::new(Commands::new(mpsc::unbounded_channel().0))
    }

    /// Runs `run` as a recipe through `commands`, in a task of `tasks`.
    fn start(commands: &Arc<Commands>, tasks: &mut JoinSet<RunStatus>, dir: &TempDir, run: &str) {
        let (commands, recipe) = (commands.clone(), recipe(dir, run));
        let log_file_path = dir.path().join("cmd.log");
        tasks.spawn(async move {
            let _ = commands
                .run(&recipe, log_file_path, &ToolConfig::default(), 1)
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
        let commands = commands();
        commands.stop_starting();

        let result = commands
            .run(
                &recipe(&dir, "touch started"),
                dir.path().join("cmd.log"),
                &ToolConfig::default(),
                1,
            )
            .await;

        assert!(result.is_err(), "the command ran after the cancel");
        assert!(!dir.path().join("started").exists());
    }

    #[tokio::test]
    async fn test_cancel_returns_only_once_the_killed_command_is_reaped() {
        let dir = TempDir::new().unwrap();
        let commands = commands();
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
        let commands = commands();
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
        let commands = commands();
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
        let commands = commands();
        commands.lock().groups.insert(pgid);

        let started = Instant::now();
        let cancelled = tokio::time::timeout(
            Duration::from_secs(15),
            cancel_level(&commands, &mut JoinSet::<()>::new()),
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
        let commands = commands();
        // A command whose process is gone but whose exit has not been reported yet. The id
        // is never signalled: it is not in `groups`.
        let pid = libc::pid_t::MAX;
        commands.lock().unreported.insert(pid);
        let mut tasks = JoinSet::<()>::new();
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
        let commands = commands();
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
