// The machine limit across bake processes, as `bake` binaries sharing one home directory
// see it: how many cores their commands hold at once, how soon a waiter starts once slots
// are freed, and what a process does when it cannot use the machine ledger.
//
// Every test gives its bakes a home directory of its own, with the user settings file
// `~/.bake/config.yaml` written by the test. Recipes log their start and end, with
// `BAKE_CPUS`, to one event log for all the projects of a test, and a watcher notes when each
// line appears, so the log shows what ran at once and how long a waiter took to start.

use std::{
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use common::{
    Leftovers, bake_recipe, cores, cpus_of, events, gone, output_within, peak, pids, position,
    printed, project_with_cookbook,
};
use rusqlite::{Connection, params};
use tempfile::TempDir;
use test_case::test_case;

mod common;

/// The file, in a recipe's working directory, that every recipe command of these tests writes
/// its pid to, so a failing test can kill whatever its bakes left running.
const PIDS: &str = "pids";

/// The longest a waiter may take to start once slots are free for it.
const START_LATENCY: Duration = Duration::from_secs(1);

/// The environment variable that sets the idle window, in milliseconds.
const IDLE_WINDOW_ENV: &str = "BAKE_IDLE_WINDOW_MS";

/// An idle window of an hour, so no recipe starts by idle admission in a test that does not
/// set a shorter one.
const NO_IDLE_WINDOW: &str = "3600000";

/// A home directory whose user settings file holds `config`.
fn home(config: &str) -> TempDir {
    let home = TempDir::new().unwrap();
    std::fs::create_dir(home.path().join(".bake")).unwrap();
    write_settings(&home, config);
    home
}

fn write_settings(home: &TempDir, config: &str) {
    std::fs::write(home.path().join(".bake/config.yaml"), config).unwrap();
}

/// The `bake` binary baking every recipe of `project`, taking machine slots but never starting
/// one by idle admission, with `home` as its home directory.
fn bake_in(home: &TempDir, project: &TempDir) -> Command {
    let mut bake = bake_recipe(project.path(), "app:", Stdio::null());
    bake.env("HOME", home.path())
        .env_remove("BAKE_NO_MACHINE_LIMIT")
        .env(IDLE_WINDOW_ENV, NO_IDLE_WINDOW);
    bake
}

fn start_in(home: &TempDir, project: &TempDir) -> Child {
    bake_in(home, project).spawn().unwrap()
}

/// A project whose cookbook `app` has `recipes`, each a `(name, YAML keys, run)` triple,
/// run at most `max_parallel` at once.
fn project(max_parallel: u32, recipes: &[(String, &[&str], String)]) -> TempDir {
    let mut yaml = String::new();
    for (name, keys, run) in recipes {
        yaml += &format!("  {name}:\n");
        for key in *keys {
            yaml += &format!("    {key}\n");
        }
        yaml += "    run: |\n";
        for line in run.lines() {
            yaml += &format!("      {line}\n");
        }
    }
    project_with_cookbook(
        &[
            &format!("maxParallel: {max_parallel}"),
            "reservedThreads: 0",
        ],
        &yaml,
    )
}

/// A project of `count` one-core recipes named `prefix0`, `prefix1` and so on, each logged
/// to `log` and running for `seconds`.
fn logged_project(
    log: &Path,
    prefix: &str,
    count: usize,
    seconds: f64,
    max_parallel: u32,
) -> TempDir {
    let recipes: Vec<_> = (0..count)
        .map(|i| {
            let name = format!("{prefix}{i}");
            let run = logged(log, &name, seconds);
            (name, &[][..], run)
        })
        .collect();
    project(max_parallel, &recipes)
}

/// A recipe command that appends `start <name> <BAKE_CPUS>` to `log`, sleeps `seconds`,
/// then appends `end <name> <BAKE_CPUS>`.
fn logged(log: &Path, name: &str, seconds: f64) -> String {
    let log = log.display();
    format!(
        "echo $$ >> {PIDS}\necho \"start {name} $BAKE_CPUS\" >> \"{log}\"\nsleep {seconds}\necho \"end {name} $BAKE_CPUS\" >> \"{log}\""
    )
}

/// A recipe command that writes its pid to [`PIDS`], logs its start to `log` and runs for 30 s.
fn holding(log: &Path, name: &str) -> String {
    format!(
        "echo $$ >> {PIDS}\necho \"start {name} $BAKE_CPUS\" >> \"{}\"\nsleep 30",
        log.display()
    )
}

/// A project of `count` one-core [`holding`] recipes named `prefix0`, `prefix1` and so on.
fn holding_project(log: &Path, prefix: &str, count: usize) -> TempDir {
    let recipes: Vec<_> = (0..count)
        .map(|i| {
            let name = format!("{prefix}{i}");
            let run = holding(log, &name);
            (name, &[][..], run)
        })
        .collect();
    project(count as u32, &recipes)
}

/// The machine ledger in `home`, waiting up to 5 s for another process's transaction.
fn ledger(home: &TempDir) -> Connection {
    let conn = Connection::open(home.path().join(".bake/machine.db")).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn
}

/// The number of rows in `table` of the machine ledger in `home`.
fn rows(home: &TempDir, table: &str) -> i64 {
    ledger(home)
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// Waits up to 10 s for `condition`.
fn wait_until(what: &str, condition: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "{what} not within 10 s");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn signal(child: &Child, signal: libc::c_int) {
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(unsafe { libc::kill(child.id() as libc::pid_t, signal) }, 0);
}

/// Cancels a bake whose recipes hold their slots and waits for it to stop them.
fn cancel(bake: Child) {
    signal(&bake, libc::SIGINT);
    output_within(bake, Duration::from_secs(20));
}

fn assert_success(output: &Output) {
    assert!(output.status.success(), "{}", printed(output));
}

/// The events of the recipes whose names start with `prefix`.
fn of(events: &[String], prefix: &str) -> Vec<String> {
    events
        .iter()
        .filter(|line| {
            line.split(' ')
                .nth(1)
                .is_some_and(|name| name.starts_with(prefix))
        })
        .cloned()
        .collect()
}

/// The lines of bake's output warning that the machine ledger in `home` cannot be used.
fn ledger_warnings(output: &Output, home: &TempDir) -> usize {
    let location = home.path().join(".bake").display().to_string();
    printed(output)
        .lines()
        .filter(|line| {
            line.contains("Warning:")
                && line.contains(&location)
                && line.contains("without the machine limit")
        })
        .count()
}

/// The line a run whose output is not a terminal prints the first time it waits for machine
/// slots.
const WAIT_NOTICE: &str = "Waiting for machine slots held by other bake processes...";

/// The lines of `output` saying the run is waiting for machine slots.
fn wait_notices(output: &Output) -> usize {
    printed(output)
        .lines()
        .filter(|line| line.contains(WAIT_NOTICE))
        .count()
}

/// The seconds `output` reports the run waited for machine slots, if it reports any.
fn waited(output: &Output) -> Option<f64> {
    printed(output).lines().find_map(|line| {
        line.strip_prefix("Waited ")?
            .strip_suffix("s for machine slots")?
            .parse()
            .ok()
    })
}

/// Watches an event log, noting when each line first appears.
struct Timeline {
    seen: Arc<Mutex<Vec<(Instant, String)>>>,
    stop: Arc<AtomicBool>,
}

impl Timeline {
    fn watch(log: &Path) -> Self {
        let (seen, stop) = (
            Arc::<Mutex<Vec<(Instant, String)>>>::default(),
            Arc::<AtomicBool>::default(),
        );
        let (lines, stopped, log) = (seen.clone(), stop.clone(), log.to_owned());
        std::thread::spawn(move || {
            while !stopped.load(Ordering::Relaxed) {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                let now = Instant::now();
                let complete = &text[..text.rfind('\n').map_or(0, |end| end + 1)];
                let mut lines = lines.lock().unwrap();
                let known = lines.len();
                lines.extend(
                    complete
                        .lines()
                        .skip(known)
                        .map(|line| (now, line.to_owned())),
                );
                drop(lines);
                std::thread::sleep(Duration::from_millis(2));
            }
        });
        Timeline { seen, stop }
    }

    /// When the first line that is `event`, or starts with `event` and a space, appeared,
    /// waiting up to `timeout` for it.
    fn wait_for(&self, event: &str, timeout: Duration) -> Instant {
        let deadline = Instant::now() + timeout;
        loop {
            let found = self.lines().into_iter().find_map(|(at, line)| {
                (line == event || line.starts_with(&format!("{event} "))).then_some(at)
            });
            if let Some(at) = found {
                return at;
            }
            assert!(Instant::now() < deadline, "no {event:?} within {timeout:?}");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn lines(&self) -> Vec<(Instant, String)> {
        self.seen.lock().unwrap().clone()
    }
}

impl Drop for Timeline {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Makes a directory writable again when dropped, so its temporary directory can be removed.
struct Writable(PathBuf);

impl Drop for Writable {
    fn drop(&mut self) {
        let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(0o755));
    }
}

#[test]
fn test_two_projects_never_run_above_the_machine_limit() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    let a = logged_project(&log, "a", 6, 0.5, 6);
    let b = logged_project(&log, "b", 6, 0.5, 6);

    let bakes = [start_in(&home, &a), start_in(&home, &b)];
    let _leftovers = [
        Leftovers::new(&bakes[0], a.path(), &[PIDS]),
        Leftovers::new(&bakes[1], b.path(), &[PIDS]),
    ];
    for bake in bakes {
        assert_success(&output_within(bake, Duration::from_secs(30)));
    }

    let events = events(&log);
    assert_eq!(peak(&events).1, 4.min(2 * cores()), "{events:?}");
}

#[test]
fn test_slots_of_a_killed_bake_go_to_a_waiter_elsewhere_within_a_second() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    let killed = holding_project(&log, "a", 4);
    let waiter = logged_project(&log, "b", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let mut killed_bake = start_in(&home, &killed);
    let _killed_leftovers = Leftovers::new(&killed_bake, killed.path(), &[PIDS]);
    for i in 0..4 {
        timeline.wait_for(&format!("start a{i}"), Duration::from_secs(10));
    }
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the waiter", || rows(&home, "waiters") == 1);

    signal(&killed_bake, libc::SIGKILL);
    let at_kill = Instant::now();
    let started = timeline.wait_for("start b0", Duration::from_secs(10));
    killed_bake.wait().unwrap();

    assert!(
        started - at_kill < START_LATENCY,
        "the waiter started {:?} after the kill",
        started - at_kill
    );
    let commands = pids(killed.path(), PIDS);
    assert_eq!(commands.len(), 4);
    assert!(
        commands.iter().all(|&pid| !gone(pid)),
        "a command of the killed bake did not survive it"
    );
    assert_success(&output_within(waiter_bake, Duration::from_secs(10)));
    for pid in commands {
        // SAFETY: killpg has no memory-safety preconditions.
        unsafe { libc::killpg(pid, libc::SIGKILL) };
    }
}

#[test]
fn test_a_dead_process_waiter_ahead_in_the_queue_stops_blocking_within_a_second() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    // Holds 3 of the 4 slots, so the dead process's waiter for 2 holds back the one for 1.
    let holder = holding_project(&log, "h", 3);
    let dead = project(
        2,
        &[("a0".to_owned(), &["cpus: 2"], logged(&log, "a0", 0.0))],
    );
    let waiter = logged_project(&log, "b", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    for i in 0..3 {
        timeline.wait_for(&format!("start h{i}"), Duration::from_secs(10));
    }
    let mut dead_bake = start_in(&home, &dead);
    let _dead_leftovers = Leftovers::new(&dead_bake, dead.path(), &[PIDS]);
    wait_until("the dead process's waiter", || rows(&home, "waiters") == 1);
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the second waiter", || rows(&home, "waiters") == 2);

    signal(&dead_bake, libc::SIGKILL);
    let at_kill = Instant::now();
    let started = timeline.wait_for("start b0", Duration::from_secs(10));
    dead_bake.wait().unwrap();

    assert!(
        started - at_kill < START_LATENCY,
        "the waiter started {:?} after the kill",
        started - at_kill
    );
    assert_success(&output_within(waiter_bake, Duration::from_secs(10)));
    let events = events(&log);
    assert!(!events.iter().any(|line| line.contains("a0")), "{events:?}");
    cancel(holder_bake);
}

#[test]
fn test_a_cancelled_bake_withdraws_its_waiter_while_its_commands_stop() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    // Each takes 4 s to stop after SIGTERM. Whichever runs first, the other waits and, holding
    // a floor above the slots left, holds back the younger waiter of the other process.
    let stopping_slowly = |name: &str| {
        let log = log.display();
        format!(
            "echo $$ >> {PIDS}\n\
             trap 'sleep 4; echo \"end {name}\" >> \"{log}\"; exit 0' TERM\n\
             echo \"start {name} $BAKE_CPUS\" >> \"{log}\"\n\
             sleep 30 &\n\
             wait"
        )
    };
    let cancelled = project(
        5,
        &[
            ("hold".to_owned(), &["cpus: 3"], stopping_slowly("hold")),
            ("next".to_owned(), &["cpus: 2"], stopping_slowly("next")),
        ],
    );
    let waiter = logged_project(&log, "b", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let cancelled_bake = start_in(&home, &cancelled);
    let _cancelled_leftovers = Leftovers::new(&cancelled_bake, cancelled.path(), &[PIDS]);
    timeline.wait_for("start", Duration::from_secs(10));
    wait_until("the cancelled bake's waiter", || {
        rows(&home, "waiters") == 1
    });
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the second waiter", || rows(&home, "waiters") == 2);

    signal(&cancelled_bake, libc::SIGINT);
    let at_cancel = Instant::now();
    let started = timeline.wait_for("start b0", Duration::from_secs(10));
    let cancelled_output = output_within(cancelled_bake, Duration::from_secs(20));

    assert!(
        started - at_cancel < START_LATENCY,
        "the waiter started {:?} after the cancel",
        started - at_cancel
    );
    let events = events(&log);
    let ended = events
        .iter()
        .position(|line| line.starts_with("end ") && !line.starts_with("end b0"));
    assert!(
        ended.is_some_and(|ended| position(&events, "start b0") < ended),
        "the waiter started only once the cancelled commands stopped: {events:?}"
    );
    assert!(
        printed(&cancelled_output).contains("cancelled by user"),
        "{}",
        printed(&cancelled_output)
    );
    assert_success(&output_within(waiter_bake, Duration::from_secs(10)));
}

#[test]
fn test_a_deleted_ledger_mid_run_falls_back_without_the_limit() {
    let home = home("machineLimit: 2");
    let log = home.path().join("events.log");
    let a = logged_project(&log, "a", 6, 1.0, 3);
    let b = logged_project(&log, "b", 6, 1.0, 3);
    let timeline = Timeline::watch(&log);
    let bakes = [start_in(&home, &a), start_in(&home, &b)];
    let _leftovers = [
        Leftovers::new(&bakes[0], a.path(), &[PIDS]),
        Leftovers::new(&bakes[1], b.path(), &[PIDS]),
    ];
    wait_until("both slots taken", || {
        timeline
            .lines()
            .iter()
            .filter(|(_, line)| line.starts_with("start"))
            .count()
            == 2
    });

    let state = home.path().join(".bake");
    for file in ["machine.db", "machine.db-wal", "machine.db-shm"] {
        let _ = std::fs::remove_file(state.join(file));
    }
    let _writable = Writable(state.clone());
    std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
    let outputs = bakes.map(|bake| output_within(bake, Duration::from_secs(30)));

    let events = events(&log);
    for (output, prefix) in outputs.iter().zip(["a", "b"]) {
        assert_success(output);
        assert_eq!(ledger_warnings(output, &home), 1, "{}", printed(output));
        let own = of(&events, prefix);
        assert_eq!(
            own.iter().filter(|line| line.starts_with("end")).count(),
            6,
            "{own:?}"
        );
        assert!(peak(&own).0 <= 3, "above maxParallel: {own:?}");
    }
    // Each process stopped counting the other's grants.
    assert!(peak(&events).1 > 2, "{events:?}");
}

#[test_case(false ; "read-only state directory")]
#[test_case(true ; "lock directory is a file")]
fn test_an_unusable_state_directory_at_start_runs_without_the_limit(lock_dir_is_a_file: bool) {
    let home = home("machineLimit: 1");
    let state = home.path().join(".bake");
    let _writable = Writable(state.clone());
    if lock_dir_is_a_file {
        std::fs::write(state.join("machine"), "").unwrap();
    } else {
        std::fs::set_permissions(&state, std::fs::Permissions::from_mode(0o555)).unwrap();
    }
    let log = home.path().join("events.log");
    let project = logged_project(&log, "r", 4, 0.5, 4);

    let output = output_within(start_in(&home, &project), Duration::from_secs(30));

    assert_success(&output);
    assert_eq!(ledger_warnings(&output, &home), 1, "{}", printed(&output));
    let events = events(&log);
    assert_eq!(peak(&events).0, 4.min(cores() as usize), "{events:?}");
}

#[test_case(true ; "BAKE_NO_MACHINE_LIMIT")]
#[test_case(false ; "machineLimit off")]
fn test_a_process_taking_no_slots_runs_while_another_holds_them_all(env_opt_out: bool) {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    let holder = holding_project(&log, "h", 4);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    for i in 0..4 {
        timeline.wait_for(&format!("start h{i}"), Duration::from_secs(10));
    }
    let free = logged_project(&log, "o", 6, 1.0, 6);
    let mut free_bake = bake_in(&home, &free);
    if env_opt_out {
        free_bake.env("BAKE_NO_MACHINE_LIMIT", "1");
    } else {
        // Settings are read at start, so the holder keeps its limit.
        write_settings(&home, "machineLimit: off");
    }

    let output = output_within(free_bake.spawn().unwrap(), Duration::from_secs(30));

    assert_success(&output);
    assert!(
        !printed(&output).contains("Warning"),
        "{}",
        printed(&output)
    );
    assert!(
        !printed(&output).contains("machine slots"),
        "{}",
        printed(&output)
    );
    let events = of(&events(&log), "o");
    assert_eq!(peak(&events).0, 6.min(cores() as usize), "{events:?}");
    // It never joined the ledger: joining and leaving would have retired an id.
    assert_eq!(rows(&home, "processes"), 1);
    assert_eq!(rows(&home, "retired"), 0);
    cancel(holder_bake);
}

#[test]
fn test_a_recipe_waiting_30_seconds_for_slots_is_not_failed() {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let holder = logged_project(&log, "h", 1, 30.0, 1);
    let waiter = logged_project(&log, "w", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));

    let at_start = Instant::now();
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    let output = output_within(waiter_bake, Duration::from_secs(60));

    assert_success(&output);
    let waited = timeline.wait_for("start w0", Duration::ZERO) - at_start;
    assert!(waited > Duration::from_secs(29), "waited only {waited:?}");
    assert_success(&output_within(holder_bake, Duration::from_secs(10)));
}

#[test]
fn test_a_command_that_fails_to_start_leaves_no_grant_behind() {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let project = TempDir::new().unwrap();
    let root = project.path();
    std::fs::write(
        root.join("bake.yml"),
        "name: failed-start\nconfig:\n  update:\n    enabled: false\n  fastFail: false\n  maxParallel: 2\n  reservedThreads: 0\n",
    )
    .unwrap();
    // "a:run" runs in a directory "b:prep" removes. It has caching off, so it is admitted at
    // the start of its level, before the cache answers for "b:run", and holds the only slot.
    std::fs::create_dir(root.join("a")).unwrap();
    std::fs::write(
        root.join("a/cookbook.yml"),
        "name: a\nrecipes:\n  run:\n    dependencies: [\"b:prep\"]\n    run: \"true\"\n",
    )
    .unwrap();
    std::fs::create_dir(root.join("b")).unwrap();
    std::fs::write(
        root.join("b/cookbook.yml"),
        format!(
            "name: b\nrecipes:\n  prep:\n    run: rm -r ../a\n  run:\n    dependencies: [prep]\n    cache:\n      outputs: []\n    run: |\n      {}\n",
            logged(&log, "ok", 0.0).replace('\n', "\n      ")
        ),
    )
    .unwrap();
    let mut bake = bake_recipe(root, ":run", Stdio::null());
    bake.env("HOME", home.path())
        .env_remove("BAKE_NO_MACHINE_LIMIT")
        .env(IDLE_WINDOW_ENV, NO_IDLE_WINDOW);

    let output = output_within(bake.spawn().unwrap(), Duration::from_secs(20));

    let text = printed(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("Failed to spawn command for recipe 'a:run'"),
        "{text}"
    );
    assert_eq!(events(&log), ["start ok 1", "end ok 1"], "{text}");
}

#[test]
fn test_eight_processes_start_a_waiter_within_a_second_of_each_release() {
    const PROCESSES: usize = 8;
    const RECIPES: usize = 2;
    let home = home("machineLimit: 2");
    let log = home.path().join("events.log");
    // Every command logs its start, then waits for this file before it runs for 0.5 s, so no
    // slot is released before all eight bakes take part.
    let go = home.path().join("go");
    let projects: Vec<TempDir> = (0..PROCESSES)
        .map(|p| {
            let recipes: Vec<_> = (0..RECIPES)
                .map(|i| {
                    let name = format!("p{p}r{i}");
                    let run = format!(
                        "echo $$ >> {PIDS}\n\
                         echo \"start {name} $BAKE_CPUS\" >> \"{log}\"\n\
                         while [ ! -e \"{go}\" ]; do sleep 0.01; done\n\
                         sleep 0.5\n\
                         echo \"end {name} $BAKE_CPUS\" >> \"{log}\"",
                        log = log.display(),
                        go = go.display()
                    );
                    (name, &[][..], run)
                })
                .collect();
            project(2, &recipes)
        })
        .collect();
    let timeline = Timeline::watch(&log);
    let bakes: Vec<Child> = projects
        .iter()
        .map(|project| start_in(&home, project))
        .collect();
    let _leftovers: Vec<Leftovers> = bakes
        .iter()
        .zip(&projects)
        .map(|(bake, project)| Leftovers::new(bake, project.path(), &[PIDS]))
        .collect();
    // Each bake takes its lock, in a file of its own, before it registers.
    let locks = home.path().join(".bake/machine");
    wait_until("all eight bakes locked", || {
        std::fs::read_dir(&locks).map_or(0, Iterator::count) == PROCESSES
    });
    wait_until("all eight bakes registered", || {
        rows(&home, "processes") == PROCESSES as i64
    });
    assert!(
        !timeline
            .lines()
            .iter()
            .any(|(_, line)| line.starts_with("end")),
        "a slot was released before every bake took part"
    );
    std::fs::write(&go, "").unwrap();
    for bake in bakes {
        assert_success(&output_within(bake, Duration::from_secs(60)));
    }

    let lines = timeline.lines();
    let total = PROCESSES * RECIPES;
    let mut started = 0;
    let mut slowest = Duration::ZERO;
    for (index, (at, line)) in lines.iter().enumerate() {
        if line.starts_with("start") {
            started += 1;
        } else if started < total {
            // A release with recipes still waiting: the next start follows it.
            let (next, _) = lines[index..]
                .iter()
                .find(|(_, line)| line.starts_with("start"))
                .unwrap_or_else(|| panic!("no start after {line:?}"));
            slowest = slowest.max(next.saturating_duration_since(*at));
        }
    }
    let events: Vec<String> = lines.into_iter().map(|(_, line)| line).collect();
    assert_eq!(started, total, "{events:?}");
    assert!(
        slowest < START_LATENCY,
        "a waiter started {slowest:?} after a release: {events:?}"
    );
    assert!(peak(&events).1 <= 2, "{events:?}");
}

#[test]
fn test_a_process_with_nothing_ready_or_waiting_does_not_poll() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    let project = logged_project(&log, "r", 1, 2.0, 1);
    let timeline = Timeline::watch(&log);
    let bake = start_in(&home, &project);
    let _leftovers = Leftovers::new(&bake, project.path(), &[PIDS]);
    timeline.wait_for("start r0", Duration::from_secs(10));
    // A process whose lock file is gone: the next transaction of any process sweeps it.
    ledger(&home)
        .execute(
            "INSERT INTO processes (id, lock_path, machine_limit, overcommit_factor, capacity_left)
             VALUES (7, ?1, 4, 1.0, 1)",
            params![b"/nonexistent/dead.lock".as_slice()],
        )
        .unwrap();

    std::thread::sleep(Duration::from_secs(1));
    let unswept = ledger(&home)
        .query_row("SELECT COUNT(*) FROM processes WHERE id = 7", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    let output = output_within(bake, Duration::from_secs(10));

    assert_eq!(
        unswept, 1,
        "a transaction ran while only a command was running"
    );
    assert_success(&output);
    // The transaction at the command's end swept it.
    assert_eq!(rows(&home, "processes"), 0);
}

#[test]
fn test_a_floor_above_the_machine_limit_is_lowered_to_it() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    // The process's capacity of 8 leaves the floor of 6 alone; the machine limit lowers it.
    let project = project(
        8,
        &[
            ("big".to_owned(), &["cpus: 6"], logged(&log, "big", 0.0)),
            ("small".to_owned(), &[], logged(&log, "small", 0.0)),
        ],
    );

    let output = output_within(start_in(&home, &project), Duration::from_secs(20));

    assert_success(&output);
    let events = events(&log);
    assert_eq!(cpus_of(&events, "big"), 4.min(cores()), "{events:?}");
    assert_eq!(cpus_of(&events, "small"), 1, "{events:?}");
}

#[test]
fn test_a_grant_released_while_the_ledger_is_busy_is_deleted_by_a_later_poll() {
    let home = home("machineLimit: 2");
    let log = home.path().join("events.log");
    // Neither command leaves a recipe of its process ready or waiting.
    let busy = project(
        2,
        &[
            ("a0".to_owned(), &[], logged(&log, "a0", 2.0)),
            ("a1".to_owned(), &[], holding(&log, "a1")),
        ],
    );
    let waiter = logged_project(&log, "b", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let busy_bake = start_in(&home, &busy);
    let _busy_leftovers = Leftovers::new(&busy_bake, busy.path(), &[PIDS]);
    timeline.wait_for("start a0", Duration::from_secs(10));
    timeline.wait_for("start a1", Duration::from_secs(10));
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the waiter", || rows(&home, "waiters") == 1);

    // Holds the ledger from before "a0" exits until well after the transaction at its exit
    // gave up waiting.
    let holder = ledger(&home);
    holder.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(
        !timeline
            .lines()
            .iter()
            .any(|(_, line)| line.starts_with("end a0")),
        "a0 exited before the ledger was held"
    );
    let exited = timeline.wait_for("end a0", Duration::from_secs(10));
    std::thread::sleep(
        (exited + Duration::from_millis(600)).saturating_duration_since(Instant::now()),
    );
    holder.execute_batch("ROLLBACK").unwrap();
    let at_free = Instant::now();
    let started = timeline.wait_for("start b0", Duration::from_secs(10));

    assert!(
        started - at_free < START_LATENCY,
        "the waiter started {:?} after the ledger was free",
        started - at_free
    );
    assert_success(&output_within(waiter_bake, Duration::from_secs(10)));
    cancel(busy_bake);
}

#[test]
fn test_a_cancel_stops_its_commands_before_it_warns_about_a_lost_ledger() {
    let home = home("machineLimit: 2");
    let log = home.path().join("events.log");
    let holder = holding_project(&log, "h", 1);
    let cancelled = holding_project(&log, "x", 2);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));
    // Its standard error is a pipe nobody reads.
    let (reader, writer) = std::io::pipe().unwrap();
    let mut filler = writer.try_clone().unwrap();
    let mut cancelled_bake = bake_in(&home, &cancelled);
    cancelled_bake.stdout(Stdio::null()).stderr(writer);
    let mut cancelled_bake = cancelled_bake.spawn().unwrap();
    let _cancelled_leftovers = Leftovers::new(&cancelled_bake, cancelled.path(), &[PIDS]);
    wait_until("the cancelled bake's command", || {
        timeline
            .lines()
            .iter()
            .any(|(_, line)| line.starts_with("start x"))
    });
    wait_until("the cancelled bake's waiter", || {
        rows(&home, "waiters") == 1
    });
    let command = pids(cancelled.path(), PIDS)[0];
    // Withdrawing the waiter fails as a lost ledger does, and the warning cannot be written.
    ledger(&home)
        .execute_batch(
            "CREATE TRIGGER refuse BEFORE DELETE ON waiters
             BEGIN SELECT RAISE(ABORT, 'refused'); END;",
        )
        .unwrap();
    std::thread::spawn(move || while filler.write_all(&[0; 4096]).is_ok() {});
    std::thread::sleep(Duration::from_millis(300));

    signal(&cancelled_bake, libc::SIGINT);
    let deadline = Instant::now() + Duration::from_secs(10);
    while !gone(command) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let stopped = gone(command);
    signal(&cancelled_bake, libc::SIGKILL);
    cancelled_bake.wait().unwrap();
    drop(reader);

    assert!(
        stopped,
        "the cancel waited on its warning before stopping the command"
    );
    cancel(holder_bake);
}

#[test]
fn test_a_ledger_lost_after_the_last_transaction_is_warned_about_when_leaving() {
    let home = home("machineLimit: 4");
    let db = home.path().join(".bake/machine.db");
    // The command exits at once, and its transaction finds the ledger whole. A child holding
    // its output open deletes the database, so the next ledger call is the one that leaves.
    let run = format!(
        "echo $$ >> {PIDS}\n(sleep 0.5; rm \"{}\"; sleep 0.5) &",
        db.display()
    );
    let project = project(1, &[("r0".to_owned(), &[], run)]);

    let output = output_within(start_in(&home, &project), Duration::from_secs(20));

    assert_success(&output);
    assert!(!db.exists());
    assert_eq!(ledger_warnings(&output, &home), 1, "{}", printed(&output));
}

#[test]
fn test_a_captured_run_of_five_waiting_recipes_says_once_that_it_waits() {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let holder = holding_project(&log, "h", 1);
    let waiter = logged_project(&log, "w", 5, 0.0, 5);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the five waiters", || rows(&home, "waiters") == 5);

    cancel(holder_bake);
    let output = output_within(waiter_bake, Duration::from_secs(20));

    assert_success(&output);
    assert_eq!(wait_notices(&output), 1, "{}", printed(&output));
    assert!(waited(&output).is_some(), "{}", printed(&output));
}

#[test]
fn test_two_recipes_waiting_through_the_same_seconds_count_them_once() {
    let home = home("machineLimit: 2");
    let log = home.path().join("events.log");
    let holder = logged_project(&log, "h", 2, 3.0, 2);
    let waiter = logged_project(&log, "w", 2, 0.0, 2);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));
    timeline.wait_for("start h1", Duration::from_secs(10));

    let at_spawn = Instant::now();
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("both waiters", || rows(&home, "waiters") == 2);
    let both_waiting = Instant::now();
    let output = output_within(waiter_bake, Duration::from_secs(20));
    assert_success(&output_within(holder_bake, Duration::from_secs(10)));

    assert_success(&output);
    let first = timeline.wait_for("start w0", Duration::ZERO);
    let last = first.max(timeline.wait_for("start w1", Duration::ZERO));
    let reported = waited(&output).unwrap_or_else(|| panic!("{}", printed(&output)));
    // One poll interval of slack each way, and the rounding to a tenth.
    let least = (first - both_waiting).as_secs_f64() - 0.3;
    let most = (last - at_spawn).as_secs_f64() + 0.3;
    assert!(
        (least..=most).contains(&reported),
        "reported {reported}s, outside {least:.2}s to {most:.2}s"
    );
}

#[test]
fn test_a_run_that_never_waits_reports_no_wait() {
    let home = home("machineLimit: 4");
    let log = home.path().join("events.log");
    let project = logged_project(&log, "r", 2, 0.0, 2);

    let output = output_within(start_in(&home, &project), Duration::from_secs(20));

    assert_success(&output);
    assert!(
        !printed(&output).contains("machine slots"),
        "{}",
        printed(&output)
    );
}

#[test]
fn test_a_cancelled_run_that_waited_reports_no_waited_time() {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let holder = holding_project(&log, "h", 1);
    let waiter = logged_project(&log, "w", 1, 0.0, 1);
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));
    let waiter_bake = start_in(&home, &waiter);
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    wait_until("the waiter", || rows(&home, "waiters") == 1);
    std::thread::sleep(Duration::from_millis(500));

    signal(&waiter_bake, libc::SIGINT);
    let output = output_within(waiter_bake, Duration::from_secs(20));

    assert!(!output.status.success(), "{}", printed(&output));
    assert_eq!(wait_notices(&output), 1, "{}", printed(&output));
    assert_eq!(waited(&output), None, "{}", printed(&output));
    cancel(holder_bake);
}

/// `bake` with `home` as its home directory, baking every recipe of `project`, verbose or
/// not, with a pty as its output through the system `script` utility, or `None` when there
/// is no `script`.
fn bake_on_a_terminal(home: &TempDir, project: &TempDir, verbose: bool) -> Option<Command> {
    let mut bake = vec![
        env!("CARGO_BIN_EXE_bake"),
        "-p",
        project.path().to_str().unwrap(),
        "app:",
    ];
    if verbose {
        bake.push("--verbose");
    }
    let mut script = Command::new("script");
    if cfg!(target_os = "macos") {
        script.args(["-q", "/dev/null"]).args(&bake);
    } else {
        let quoted: Vec<String> = bake.iter().map(|arg| format!("'{arg}'")).collect();
        script.args(["-qec", &quoted.join(" "), "/dev/null"]);
    }
    script
        .env("HOME", home.path())
        .env_remove("BAKE_NO_MACHINE_LIMIT")
        .env(IDLE_WINDOW_ENV, NO_IDLE_WINDOW)
        .env_remove("BAKE_CPUS")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let found = Command::new("sh")
        .args(["-c", "command -v script"])
        .output()
        .is_ok_and(|output| output.status.success());
    found.then_some(script)
}

#[test_case(false ; "spinners")]
#[test_case(true ; "verbose")]
fn test_a_waiting_recipe_on_a_terminal_is_shown_waiting(verbose: bool) {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let holder = logged_project(&log, "h", 1, 2.0, 1);
    let waiter = logged_project(&log, "w", 1, 0.0, 1);
    let Some(mut on_terminal) = bake_on_a_terminal(&home, &waiter, verbose) else {
        eprintln!("skipped: no `script` utility to give bake a terminal");
        return;
    };
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));

    let waiter_bake = on_terminal.spawn().unwrap();
    let _waiter_leftovers = Leftovers::new(&waiter_bake, waiter.path(), &[PIDS]);
    let output = output_within(waiter_bake, Duration::from_secs(20));

    assert_success(&output);
    let text = printed(&output);
    if verbose {
        // Verbose output has no spinners, so the notice says it once.
        assert_eq!(wait_notices(&output), 1, "{text}");
    } else {
        assert!(
            text.contains("Baking recipe app:w0... (waiting for machine slots)"),
            "{text}"
        );
        assert_eq!(wait_notices(&output), 0, "{text}");
    }
    assert_success(&output_within(holder_bake, Duration::from_secs(10)));
}

#[test]
fn test_a_fast_failed_run_that_waited_reports_its_waited_time() {
    let home = home("machineLimit: 1");
    let log = home.path().join("events.log");
    let holder = logged_project(&log, "h", 1, 1.5, 1);
    let failing = project_with_cookbook(
        &["fastFail: true", "maxParallel: 1", "reservedThreads: 0"],
        &format!("  bad:\n    run: |\n      echo $$ >> {PIDS}\n      exit 1\n"),
    );
    let timeline = Timeline::watch(&log);
    let holder_bake = start_in(&home, &holder);
    let _holder_leftovers = Leftovers::new(&holder_bake, holder.path(), &[PIDS]);
    timeline.wait_for("start h0", Duration::from_secs(10));

    let failing_bake = start_in(&home, &failing);
    let _failing_leftovers = Leftovers::new(&failing_bake, failing.path(), &[PIDS]);
    let output = output_within(failing_bake, Duration::from_secs(20));

    assert!(!output.status.success(), "{}", printed(&output));
    assert!(waited(&output).is_some(), "{}", printed(&output));
    assert_success(&output_within(holder_bake, Duration::from_secs(10)));
}

/// The bake of `project` that [`bake_in`] runs, with an idle window of 200 ms.
fn start_measuring_in(home: &TempDir, project: &TempDir) -> Child {
    let mut bake = bake_in(home, project);
    bake.env(IDLE_WINDOW_ENV, "200");
    bake.spawn().unwrap()
}

/// The 1-minute load average, or `None` when the system does not report it.
fn load_average() -> Option<f64> {
    let mut load = [0.0];
    // SAFETY: `load` has room for the one sample asked for.
    (unsafe { libc::getloadavg(load.as_mut_ptr(), 1) } == 1).then_some(load[0])
}

#[test]
fn test_a_waiter_starts_beyond_the_limit_on_an_idle_machine() {
    if load_average().is_none_or(|load| load > f64::from(cores() - 1)) {
        eprintln!("skipped: the machine is not idle enough to test idle admission");
        return;
    }
    // A factor of 2 lets one recipe start beyond the limit of 1 while the other holds it.
    let home = home("machineLimit: 1\novercommitFactor: 2");
    let log = home.path().join("events.log");
    let project = holding_project(&log, "h", 2);
    let timeline = Timeline::watch(&log);
    let bake = start_measuring_in(&home, &project);
    let _leftovers = Leftovers::new(&bake, project.path(), &[PIDS]);

    timeline.wait_for("start h0", Duration::from_secs(20));
    timeline.wait_for("start h1", Duration::from_secs(20));

    let events = events(&log);
    assert_eq!(cpus_of(&events, "h0"), 1, "{events:?}");
    assert_eq!(cpus_of(&events, "h1"), 1, "{events:?}");
    let idle_admitted: i64 = ledger(&home)
        .query_row(
            "SELECT value FROM meta WHERE key = 'idle_admitted_ms'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(idle_admitted > 0);
    cancel(bake);
}

#[test]
fn test_a_factor_of_one_never_starts_a_waiter_beyond_the_limit() {
    let home = home("machineLimit: 1\novercommitFactor: 1.0");
    let log = home.path().join("events.log");
    let project = logged_project(&log, "r", 2, 2.0, 2);
    let bake = start_measuring_in(&home, &project);
    let _leftovers = Leftovers::new(&bake, project.path(), &[PIDS]);

    assert_success(&output_within(bake, Duration::from_secs(30)));

    let events = events(&log);
    assert_eq!(peak(&events), (1, 1), "{events:?}");
}
