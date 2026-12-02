// Lifecycle of a recipe command: its process group, its standard input, when
// its exit is reported, the CPU time it used and how cancelling a run stops it.
//
// Most tests call `bake::baker` directly. The standard input and cancellation
// tests drive the `bake` binary instead: the test process's own standard input
// may or may not be a terminal under `cargo test`, and cancellation is bake's
// response to a signal sent to its own process.

use std::{
    io::Write,
    os::{
        fd::{AsRawFd, FromRawFd, OwnedFd},
        unix::process::CommandExt,
    },
    process::{Child, Command, Output, Stdio},
    ptr::null_mut,
    time::{Duration, Instant},
};

use bake::{
    baker,
    project::{Recipe, config::ToolConfig},
};
use common::{
    Leftovers, bake_recipe, gone, output_within, pid_in, pids, printed, project,
    project_with_cookbook, start_bake,
};
use tempfile::TempDir;
use test_case::test_case;

mod common;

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

#[tokio::test]
async fn test_command_and_its_child_share_their_own_process_group() {
    let dir = TempDir::new().unwrap();
    // The inner `sh` is a child of the command; `true` keeps the outer shell
    // from exec'ing it in place.
    let recipe = recipe(&dir, "ps -o pgid= -p $$; sh -c 'ps -o pgid= -p $$'; true");
    let running = baker::spawn_recipe(
        &recipe,
        dir.path().join("cmd.log"),
        &ToolConfig::default(),
        1,
    )
    .unwrap();
    let pid = running.pid;
    running.exit.await.unwrap().unwrap();
    let (stdout, _) = running.output.await.unwrap().unwrap();

    let pgids: Vec<libc::pid_t> = stdout
        .split_whitespace()
        .map(|pgid| pgid.parse().unwrap())
        .collect();
    assert_eq!(pgids, [pid, pid], "command and child process groups");
    // SAFETY: getpgrp has no preconditions.
    assert_ne!(pid, unsafe { libc::getpgrp() });
}

#[tokio::test]
async fn test_failed_command_keeps_exit_code_cpu_time_and_output() {
    let dir = TempDir::new().unwrap();
    let recipe = recipe(&dir, "echo out; echo err >&2; exit 3");
    let result = baker::run_recipe(
        &recipe,
        dir.path().join("cmd.log"),
        &ToolConfig::default(),
        1,
    )
    .await
    .unwrap();

    assert_eq!(result.exit_code, 3);
    assert!(result.cpu_time > Duration::ZERO, "no CPU time reported");
    assert!(result.exited >= result.started);
    assert_eq!(result.stdout, "out\n");
    assert_eq!(result.stderr, "err\n");
}

#[tokio::test]
async fn test_cpu_time_includes_waited_for_children() {
    let dir = TempDir::new().unwrap();
    // `yes` burns CPU for about 1 s in a child the command waits for.
    let recipe = recipe(
        &dir,
        "yes > /dev/null & p=$!; sleep 1; kill $p; wait $p || true",
    );
    let result = baker::run_recipe(
        &recipe,
        dir.path().join("cmd.log"),
        &ToolConfig::default(),
        1,
    )
    .await
    .unwrap();

    assert_eq!(result.exit_code, 0);
    let cpu = result.cpu_time.as_secs_f64();
    assert!(
        (0.5..1.5).contains(&cpu),
        "CPU time {cpu:.3} s, expected about 1 s"
    );
}

#[tokio::test]
async fn test_exit_is_reported_before_output_is_drained() {
    let dir = TempDir::new().unwrap();
    // A detached descendant keeps stdout and stderr open for 5 s after the
    // command itself has exited.
    let recipe = recipe(&dir, "(sleep 5 &); exit 0");
    let running = baker::spawn_recipe(
        &recipe,
        dir.path().join("cmd.log"),
        &ToolConfig::default(),
        1,
    )
    .unwrap();

    let exit = tokio::time::timeout(Duration::from_secs(1), running.exit).await;
    let draining = !running.output.is_finished();
    // The sleep is still in the command's process group: kill it before any
    // assertion can fail, so it never outlives the test.
    // SAFETY: killpg has no memory-safety preconditions.
    unsafe { libc::killpg(running.pid, libc::SIGKILL) };

    let exit = exit
        .expect("exit not reported within 1 s")
        .unwrap()
        .unwrap();
    assert!(exit.status.success());
    assert!(draining, "output was drained before the descendant exited");
    tokio::time::timeout(Duration::from_secs(1), running.output)
        .await
        .expect("output still draining after the descendant was killed")
        .unwrap()
        .unwrap();
}

#[tokio::test]
async fn test_command_killed_by_a_signal_has_exit_code_minus_one() {
    let dir = TempDir::new().unwrap();
    let recipe = recipe(&dir, "kill -9 $$");
    let result = baker::run_recipe(
        &recipe,
        dir.path().join("cmd.log"),
        &ToolConfig::default(),
        1,
    )
    .await
    .unwrap();

    assert_eq!(result.exit_code, -1);
}

/// A project whose cookbook `app` has one recipe, `name`, running `run`.
fn project_with_recipe(name: &str, run: &str) -> TempDir {
    project(&[], &[(name, run)])
}

/// A project whose recipe `app:ask` reads one line from standard input and prints it.
fn ask_project() -> TempDir {
    project_with_recipe("ask", "read x; echo $x")
}

/// Runs `cmd` to completion, killing it and failing the test if it is still
/// running after 10 s (a command stopped on a terminal read hangs bake).
fn output_within_10s(mut cmd: Command) -> Output {
    output_within(cmd.spawn().unwrap(), Duration::from_secs(10))
}

#[test]
fn test_command_reads_bake_stdin_when_it_is_a_pipe() {
    let project = ask_project();
    let (reader, mut writer) = std::io::pipe().unwrap();
    writer.write_all(b"hi\n").unwrap();
    drop(writer);

    let output = output_within_10s(bake_recipe(project.path(), "app:ask", reader.into()));

    assert!(output.status.success(), "bake failed: {output:?}");
    let log = std::fs::read_to_string(project.path().join(".bake/logs/app.ask.log")).unwrap();
    assert_eq!(log, "hi\n");
}

#[test]
fn test_command_reads_end_of_input_when_bake_stdin_is_a_terminal() {
    let project = ask_project();
    let (mut master, mut slave) = (0, 0);
    // SAFETY: openpty writes two descriptors through valid pointers; a null
    // name, termios and window size are allowed.
    let rc = unsafe { libc::openpty(&mut master, &mut slave, null_mut(), null_mut(), null_mut()) };
    assert_eq!(rc, 0, "openpty: {}", std::io::Error::last_os_error());
    // SAFETY: both descriptors were just opened by openpty and nothing else owns them.
    let (master, slave) = unsafe { (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(slave)) };

    let mut cmd = bake_recipe(project.path(), "app:ask", slave.into());
    // Make the pty bake's controlling terminal, as an interactive shell would,
    // so a background process group reading from it is stopped by SIGTTIN.
    // SAFETY: setsid and ioctl are async-signal-safe and allocate nothing.
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let output = output_within_10s(cmd);
    drop(master);

    // `read` hits end of input, so `set -e` ends the command with exit code 1.
    let text = printed(&output);
    assert!(!output.status.success(), "bake succeeded: {text}");
    assert!(
        text.contains("Recipe app:ask failed with exit code 1"),
        "{text}"
    );
}

#[test]
fn test_scheduler_reports_a_signal_killed_command_with_exit_code_minus_one() {
    let project = project_with_recipe("die", "kill -9 $$");

    let output = output_within_10s(bake_recipe(project.path(), "app:die", Stdio::null()));

    let text = printed(&output);
    assert!(!output.status.success(), "bake succeeded: {text}");
    assert!(
        text.contains("Recipe app:die failed with exit code -1"),
        "{text}"
    );
}

// Cancellation: what happens to a recipe command when bake cancels its run.
//
// Bake cancels on SIGINT (Ctrl-C), on SIGTERM and, with `fastFail` on, when a
// recipe fails. Cancelling stops commands from starting, sends SIGTERM to the
// process group of every command whose recipe is in progress, sends SIGKILL to
// each of those groups that still has a process once the 5 s grace period has
// passed, waits until the exit of every command it started has been reported,
// then exits non-zero. A failure with `fastFail` off cancels nothing.
//
// | state \ event              | SIGINT      | SIGTERM     | sibling fails, | sibling fails,  | grace expiry | second SIGINT |
// |                            |             |             | fastFail on    | fastFail off    |              | or SIGTERM    |
// |----------------------------|-------------|-------------|----------------|-----------------|--------------|---------------|
// | not started                | never runs  | never runs  | never runs     | runs as usual   | never runs   | ignored       |
// | starting                   | (1)         | (1)         | (1)            | runs as usual   | (1)          | ignored       |
// | running                    | SIGTERM     | SIGTERM     | SIGTERM        | keeps running   | SIGKILL      | ignored (2)   |
// | leader exited, group alive | SIGTERM (3) | SIGTERM (3) | SIGTERM (3)    | keeps running   | SIGKILL (3)  | ignored (2)   |
// | exited, group empty        | nothing (4) | nothing (4) | nothing (4)    | nothing         | nothing (4)  | ignored       |
// | members bake may not signal| SIGTERM (5) | SIGTERM (5) | SIGTERM (5)    | keeps running   | SIGKILL (5)  | ignored       |
//
// SIGTERM and SIGKILL go to the command's whole process group.
// "not started": waiting for a cache lookup, an execution slot or an earlier
// level. "running": the command's own process is alive. "leader exited, group
// alive": the command has exited but processes it started remain in its group
// while its recipe is still in progress.
// (1) Starting a command and cancelling exclude each other: a start that began
//     first finishes and the command is then running; otherwise it never starts.
// (2) The grace expiry still bounds the stop at 5 s after the first signal.
// (3) Whether the command exited before the cancel or during the grace period.
//     A process left in the group after its recipe finished is not reached,
//     like one that moved to another process group.
// (4) `killpg` reports ESRCH for an empty group, which is not an error.
// (5) A group whose remaining processes bake may not signal (EPERM): an
//     unreaped zombie whose parent left the group, or a process of another
//     user. Bake warns about the group once grace + grace (10 s) have passed
//     and exits non-zero.

/// Sends `signal` to bake's own process only, never to its process group.
fn signal(bake: &Child, signal: libc::c_int) {
    // SAFETY: kill has no memory-safety preconditions.
    let rc = unsafe { libc::kill(bake.id() as libc::pid_t, signal) };
    assert_eq!(rc, 0, "kill: {}", std::io::Error::last_os_error());
}

/// Sleeps until half a second before the 5 s grace period after `signalled`
/// ends, when a process that ignores SIGTERM must still be running.
fn sleep_until_just_before_the_grace_period_ends(signalled: Instant) {
    let just_before = signalled + Duration::from_millis(4500);
    std::thread::sleep(just_before.saturating_duration_since(Instant::now()));
}

/// Run by a recipe: start `sleep 60` in the background, in the command's own
/// process group, record both pids and wait for it.
const SHELL_WITH_BACKGROUND_CHILD: &str =
    "sleep 60 & echo $! > child.pid\necho $$ > shell.pid\nwait";

#[test_case(libc::SIGINT ; "sigint")]
#[test_case(libc::SIGTERM ; "sigterm")]
fn test_signal_to_bake_stops_the_command_and_its_background_child(sig: libc::c_int) {
    let project = project(&[], &[("serve", SHELL_WITH_BACKGROUND_CHILD)]);
    let bake = start_bake(project.path(), "app:serve");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");

    let signalled = Instant::now();
    signal(&bake, sig);
    let output = output_within(bake, Duration::from_secs(20));
    let elapsed = signalled.elapsed();

    let text = printed(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("Bake process cancelled by user."), "{text}");
    assert!(gone(shell), "the command outlived bake");
    assert!(gone(child), "the command's background child outlived bake");
    // Both stop on SIGTERM, so bake does not wait for the grace period.
    assert!(
        elapsed < Duration::from_secs(3),
        "bake took {elapsed:?} to stop"
    );
}

#[test]
fn test_command_ignoring_sigterm_is_killed_about_5s_after_the_signal() {
    let run = format!("trap '' TERM\n{SHELL_WITH_BACKGROUND_CHILD}");
    let project = project(&[], &[("stubborn", &run)]);
    let bake = start_bake(project.path(), "app:stubborn");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");

    let signalled = Instant::now();
    signal(&bake, libc::SIGINT);
    sleep_until_just_before_the_grace_period_ends(signalled);
    assert!(
        !gone(shell),
        "the command was killed before the grace period"
    );
    assert!(!gone(child), "the child was killed before the grace period");
    let output = output_within(bake, Duration::from_secs(20));
    let elapsed = signalled.elapsed();

    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
    assert!(gone(shell), "the command outlived bake");
    assert!(gone(child), "the command's background child outlived bake");
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(7)).contains(&elapsed),
        "bake stopped {elapsed:?} after the signal, expected about 5 s"
    );
}

#[test]
fn test_child_ignoring_sigterm_is_killed_after_the_grace_period_once_its_shell_exited() {
    // The shell dies on SIGTERM; the child, in the same process group, ignores
    // it. The child writes its own pid once it ignores SIGTERM, so the signal
    // cannot arrive first.
    let run = "(trap '' TERM; exec sh -c 'echo $$ > child.pid; exec sleep 60') &\n\
               echo $$ > shell.pid\nwait";
    let project = project(&[], &[("serve", run)]);
    let bake = start_bake(project.path(), "app:serve");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");

    let signalled = Instant::now();
    signal(&bake, libc::SIGTERM);
    std::thread::sleep(Duration::from_secs(1));
    assert!(gone(shell), "the shell did not exit on SIGTERM");
    assert!(!gone(child), "the child did not outlive its shell");
    sleep_until_just_before_the_grace_period_ends(signalled);
    assert!(!gone(child), "the child was killed before the grace period");
    let output = output_within(bake, Duration::from_secs(20));
    let elapsed = signalled.elapsed();

    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
    assert!(gone(child), "the child outlived bake");
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(7)).contains(&elapsed),
        "bake stopped {elapsed:?} after the signal, expected about 5 s"
    );
}

#[test]
fn test_child_ignoring_sigterm_is_killed_after_the_grace_period_when_its_shell_exited_before_the_signal()
 {
    // The shell exits at once; its child, in the same process group, ignores
    // SIGTERM and keeps the shell's stdout open, so the recipe stays in progress.
    let run = "(trap '' TERM; exec sh -c 'echo $$ > child.pid; exec sleep 60') &\n\
               echo $$ > shell.pid";
    let project = project(&[], &[("serve", run)]);
    let bake = start_bake(project.path(), "app:serve");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");
    let deadline = Instant::now() + Duration::from_secs(10);
    while !gone(shell) {
        assert!(
            Instant::now() < deadline,
            "the shell was not reaped within 10 s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    let signalled = Instant::now();
    signal(&bake, libc::SIGINT);
    sleep_until_just_before_the_grace_period_ends(signalled);
    assert!(!gone(child), "the child was killed before the grace period");
    let output = output_within(bake, Duration::from_secs(20));
    let elapsed = signalled.elapsed();

    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
    assert!(gone(child), "the child outlived bake");
    assert!(
        (Duration::from_secs(4)..Duration::from_secs(7)).contains(&elapsed),
        "bake stopped {elapsed:?} after the signal, expected about 5 s"
    );
}

/// Fills the pipe that `writer` writes to, so the next write to it by anyone
/// blocks until its reader reads.
fn fill_pipe(writer: &mut std::io::PipeWriter) {
    let fd = writer.as_raw_fd();
    // SAFETY: fcntl on a descriptor `writer` owns has no other preconditions.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    // Writes byte by byte without blocking until no room is left, so even a
    // one-byte write blocks afterwards. The flag is shared with every copy of
    // the descriptor, so it is cleared again before anyone else writes.
    // SAFETY: as above.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) };
    while writer.write(b".").is_ok() {}
    // SAFETY: as above.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags) };
}

#[test]
fn test_signal_stops_the_command_while_bake_stdout_is_full() {
    let project = project(&[], &[("serve", SHELL_WITH_BACKGROUND_CHILD)]);
    let (mut reader, mut writer) = std::io::pipe().unwrap();
    let mut cmd = bake_recipe(project.path(), "app:serve", Stdio::null());
    cmd.stdout(writer.try_clone().unwrap());
    let bake = cmd.spawn().unwrap();
    // The command keeps a copy of the write end, which would keep the pipe open.
    drop(cmd);
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");

    // Bake's next write to standard output blocks until the pipe is read.
    fill_pipe(&mut writer);
    drop(writer);
    signal(&bake, libc::SIGINT);
    let deadline = Instant::now() + Duration::from_secs(3);
    while !(gone(shell) && gone(child)) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let stopped = gone(shell) && gone(child);
    // Lets bake write what it held back, so it can exit.
    std::thread::spawn(move || std::io::copy(&mut reader, &mut std::io::sink()));
    let output = output_within(bake, Duration::from_secs(20));

    assert!(
        stopped,
        "the command outlived the signal while stdout was full"
    );
    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
}

#[test]
fn test_signal_stops_the_command_when_bake_stdout_is_closed() {
    let project = project(&[], &[("serve", SHELL_WITH_BACKGROUND_CHILD)]);
    let mut bake = start_bake(project.path(), "app:serve");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");

    // Bake's next write to standard output fails with EPIPE.
    drop(bake.stdout.take());
    signal(&bake, libc::SIGINT);
    let output = output_within(bake, Duration::from_secs(20));

    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
    assert!(gone(shell), "the command outlived bake");
    assert!(gone(child), "the command's background child outlived bake");
}

#[test]
fn test_fast_fail_on_a_panicked_recipe_task_stops_its_sibling_when_output_is_closed() {
    // In verbose mode a recipe's task prints when its command finishes, which
    // panics the task once bake's standard output is closed.
    let project = project(
        &[
            "fastFail: true",
            "verbose: true",
            "maxParallel: 2",
            "reservedThreads: 0",
        ],
        &[
            ("serve", SHELL_WITH_BACKGROUND_CHILD),
            (
                "finish",
                "echo $$ > finish.pid\n\
                 i=0\nwhile [ ! -e go ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done",
            ),
        ],
    );
    let mut bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(
        &bake,
        project.path(),
        &["shell.pid", "child.pid", "finish.pid"],
    );
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");
    pid_in(project.path(), "finish.pid");

    // Bake's next writes to standard output and standard error fail with EPIPE.
    drop(bake.stdout.take());
    drop(bake.stderr.take());
    std::fs::write(project.path().join("app/go"), "").unwrap();
    let output = output_within(bake, Duration::from_secs(20));

    assert_eq!(output.status.code(), Some(1));
    assert!(gone(shell), "serve outlived bake");
    assert!(gone(child), "serve's background child outlived bake");
}

#[test]
fn test_a_cached_recipe_restored_once_output_is_closed_leaves_its_sibling_stoppable() {
    // In verbose mode bake reports each cached recipe once it is restored, which fails
    // once bake's standard output is closed.
    let project = project_with_cookbook(
        &["verbose: true", "maxParallel: 2", "reservedThreads: 0"],
        &format!(
            "  cached:\n    cache: {{outputs: [out.txt]}}\n    run: echo data > out.txt\n  \
             serve:\n    run: |\n{}",
            SHELL_WITH_BACKGROUND_CHILD
                .lines()
                .map(|line| format!("      {line}\n"))
                .collect::<String>()
        ),
    );
    let stored = output_within_10s(bake_recipe(project.path(), "app:cached", Stdio::null()));
    assert!(stored.status.success(), "{}", printed(&stored));
    // A FIFO in place of the output holds the restore until the test reads it.
    let out = project.path().join("app/out.txt");
    std::fs::remove_file(&out).unwrap();
    let fifo = std::ffi::CString::new(out.to_str().unwrap()).unwrap();
    // SAFETY: `fifo` is a valid NUL-terminated path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o644) }, 0);

    let mut bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(&bake, project.path(), &["shell.pid", "child.pid"]);
    let shell = pid_in(project.path(), "shell.pid");
    let child = pid_in(project.path(), "child.pid");
    drop(bake.stdout.take());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(std::fs::read(out)));
    let restored = rx
        .recv_timeout(Duration::from_secs(10))
        .expect("the cached output was not restored within 10 s");
    assert_eq!(restored.unwrap(), b"data\n");
    std::thread::sleep(Duration::from_secs(1));
    let early_exit = bake.try_wait().unwrap();
    assert!(
        early_exit.is_none(),
        "bake exited with {early_exit:?} once the cached recipe was restored"
    );

    signal(&bake, libc::SIGINT);
    let output = output_within(bake, Duration::from_secs(20));

    let text = printed(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    // The report that could not be written changes nothing else about the run.
    assert!(!text.contains("panicked"), "{text}");
    assert!(gone(shell), "serve outlived bake");
    assert!(gone(child), "serve's background child outlived bake");
}

/// Run by a recipe: fail once `test.pid` exists, giving up after 10 s.
const FAIL_ONCE_TEST_STARTED: &str =
    "i=0\nwhile [ ! -s test.pid ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\nexit 1";

#[test]
fn test_fast_fail_stops_a_running_sibling() {
    let project = project(
        &["fastFail: true", "maxParallel: 2", "reservedThreads: 0"],
        &[
            ("lint", FAIL_ONCE_TEST_STARTED),
            (
                "test",
                "sleep 60 & echo $! > child.pid\necho $$ > test.pid\nwait",
            ),
        ],
    );
    let bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(&bake, project.path(), &["test.pid", "child.pid"]);
    let test = pid_in(project.path(), "test.pid");
    let child = pid_in(project.path(), "child.pid");

    let output = output_within(bake, Duration::from_secs(20));

    let text = printed(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(text.contains("Fast fail triggered"), "{text}");
    assert!(
        text.contains("Recipe app:lint failed with exit code 1"),
        "{text}"
    );
    // Stopped by the cancel, so not reported as a failure of its own.
    assert!(!text.contains("Recipe app:test failed"), "{text}");
    assert!(gone(test), "test outlived bake");
    assert!(gone(child), "test's background child outlived bake");
}

#[test]
fn test_without_fast_fail_a_failure_does_not_stop_its_siblings() {
    let project = project(
        &["fastFail: false", "maxParallel: 2", "reservedThreads: 0"],
        &[
            ("lint", FAIL_ONCE_TEST_STARTED),
            ("test", "echo $$ > test.pid\nsleep 1\necho done > test.done"),
        ],
    );
    let bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(&bake, project.path(), &["test.pid"]);

    let output = output_within(bake, Duration::from_secs(20));

    let text = printed(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("Recipe app:lint failed with exit code 1"),
        "{text}"
    );
    assert!(
        project.path().join("app/test.done").exists(),
        "test did not finish: {text}"
    );
}

#[test]
fn test_recipes_waiting_for_a_slot_never_start_once_cancelled() {
    // One execution slot: whichever recipe takes it first runs, the other waits.
    let run = "echo $$ >> started.pids\nexec sleep 60";
    let project = project(
        &["maxParallel: 1", "reservedThreads: 0"],
        &[("first", run), ("second", run)],
    );
    let bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(&bake, project.path(), &["started.pids"]);
    let started = pid_in(project.path(), "started.pids");

    signal(&bake, libc::SIGINT);
    let output = output_within(bake, Duration::from_secs(20));

    assert_eq!(output.status.code(), Some(1), "{}", printed(&output));
    assert_eq!(
        pids(project.path(), "started.pids"),
        [started],
        "a recipe started after the cancel"
    );
    assert!(gone(started), "the running recipe outlived bake");
}
