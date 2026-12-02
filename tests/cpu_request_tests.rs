// CPU grants as the `bake` binary hands them out: how many recipe commands run at once,
// the `BAKE_CPUS` value each command sees, a bake run started by a recipe, and when a
// command's cores come back.
//
// Recipes log their start and end, with `BAKE_CPUS`, to an event log (see
// `common::logged_run`), so the order of the lines shows what ran at once.

use std::{
    process::Stdio,
    time::{Duration, Instant},
};

use common::{
    EVENTS, Leftovers, bake_recipe, cores, cpus_of, events, gone, logged_run, output_within,
    pid_in, position, printed, project, project_with_cookbook, start_bake,
};
use test_case::test_case;

mod common;

/// A cookbook entry for recipe `name` with the extra YAML `keys`, running `run`.
fn recipe(name: &str, keys: &[&str], run: &str) -> String {
    let mut yaml = format!("  {name}:\n");
    for key in keys {
        yaml += &format!("    {key}\n");
    }
    yaml += "    run: |\n";
    for line in run.lines() {
        yaml += &format!("      {line}\n");
    }
    yaml
}

#[test]
fn test_undeclared_recipes_run_as_many_at_once_as_max_parallel() {
    let names: Vec<String> = (0..8).map(|i| format!("r{i}")).collect();
    let runs: Vec<String> = names.iter().map(|name| logged_run(name, 0.5)).collect();
    let recipes: Vec<(&str, &str)> = names
        .iter()
        .zip(&runs)
        .map(|(name, run)| (name.as_str(), run.as_str()))
        .collect();
    let project = project(&["maxParallel: 3", "reservedThreads: 0"], &recipes);

    let output = output_within(start_bake(project.path(), "app:"), Duration::from_secs(30));

    assert!(output.status.success(), "{}", printed(&output));
    let events = events(&project.path().join("app").join(EVENTS));
    let expected = 3.min(cores());
    assert_eq!(
        common::peak(&events),
        (expected as usize, expected),
        "{events:?}"
    );
    for name in &names {
        assert_eq!(cpus_of(&events, name), 1, "{events:?}");
    }
}

// Bake itself runs with BAKE_CPUS=5. The recipe declares no CPU request, so its grant is 1.
#[test_case(false, false ; "inherited environment")]
#[test_case(false, true ; "inherited environment listing BAKE_CPUS")]
#[test_case(true, false ; "clean environment")]
#[test_case(true, true ; "clean environment listing BAKE_CPUS")]
fn test_a_command_sees_its_grant_as_bake_cpus(clean_environment: bool, listed: bool) {
    let environment = if listed {
        "environment: [BAKE_CPUS]"
    } else {
        "environment: []"
    };
    let project = project_with_cookbook(
        &[&format!("cleanEnvironment: {clean_environment}")],
        &recipe("show", &[environment], "echo \"$BAKE_CPUS\" > cpus.txt"),
    );
    let mut bake = bake_recipe(project.path(), "app:show", Stdio::null());
    bake.env("BAKE_CPUS", "5");

    let output = output_within(bake.spawn().unwrap(), Duration::from_secs(10));

    assert!(output.status.success(), "{}", printed(&output));
    let seen = std::fs::read_to_string(project.path().join("app/cpus.txt")).unwrap();
    assert_eq!(seen, "1\n");
}

#[test]
fn test_a_bake_run_by_a_recipe_stays_within_the_recipes_grant() {
    let inner_runs: Vec<(String, String)> = (0..6)
        .map(|i| (format!("r{i}"), logged_run(&format!("r{i}"), 0.3)))
        .collect();
    let inner_recipes: Vec<(&str, &str)> = inner_runs
        .iter()
        .map(|(name, run)| (name.as_str(), run.as_str()))
        .collect();
    let inner = project(&["maxParallel: 4", "reservedThreads: 0"], &inner_recipes);
    let outer = project_with_cookbook(
        &["maxParallel: 4", "reservedThreads: 0"],
        &recipe(
            "outer",
            &["cpus: 2"],
            &format!(
                "\"{}\" -p \"{}\" app:",
                env!("CARGO_BIN_EXE_bake"),
                inner.path().display()
            ),
        ),
    );

    let output = output_within(
        start_bake(outer.path(), "app:outer"),
        Duration::from_secs(30),
    );

    assert!(output.status.success(), "{}", printed(&output));
    let events = events(&inner.path().join("app").join(EVENTS));
    let expected = 2.min(cores());
    assert_eq!(
        common::peak(&events),
        (expected as usize, expected),
        "{events:?}"
    );
}

#[test_case(true ; "verbose")]
#[test_case(false ; "not verbose")]
fn test_a_floor_above_an_inherited_bake_cpus_is_lowered(verbose: bool) {
    let project = project_with_cookbook(
        &[
            "maxParallel: 4",
            "reservedThreads: 0",
            &format!("verbose: {verbose}"),
        ],
        &recipe(
            "test",
            &["cpus: {min: 4, max: 8}"],
            "echo \"$BAKE_CPUS\" > cpus.txt",
        ),
    );
    let mut bake = bake_recipe(project.path(), "app:test", Stdio::null());
    bake.env("BAKE_CPUS", "2");

    let output = output_within(bake.spawn().unwrap(), Duration::from_secs(10));

    let text = printed(&output);
    assert!(output.status.success(), "{text}");
    let used = 2.min(cores());
    let seen = std::fs::read_to_string(project.path().join("app/cpus.txt")).unwrap();
    assert_eq!(seen, format!("{used}\n"));
    let reported = text
        .lines()
        .any(|line| line.contains("app:test") && line.contains(&format!("4 lowered to {used}")));
    assert_eq!(reported, verbose, "{text}");
}

#[test_case("0" ; "zero")]
#[test_case("two" ; "a word")]
#[test_case("" ; "empty")]
#[test_case(" 2" ; "a leading space")]
fn test_an_invalid_inherited_bake_cpus_refuses_before_any_recipe_runs(value: &str) {
    let project = project(&[], &[("touch", "touch ran")]);
    let mut bake = bake_recipe(project.path(), "app:touch", Stdio::null());
    bake.env("BAKE_CPUS", value);

    let output = output_within(bake.spawn().unwrap(), Duration::from_secs(10));

    let text = printed(&output);
    assert!(!output.status.success(), "{text}");
    assert!(
        text.contains("BAKE_CPUS") && text.contains(&format!("{value:?}")),
        "{text}"
    );
    assert!(!project.path().join("app/ran").exists(), "a recipe ran");
}

/// Run by a recipe: log its start and end, leaving a child that holds its standard output
/// open for 3 s after it exits, then logs `drained <name>`.
fn exit_holding_output(name: &str) -> String {
    format!(
        "echo \"start {name} $BAKE_CPUS\" >> {EVENTS}\n\
         (sleep 3; echo \"drained {name}\" >> {EVENTS}) &\n\
         echo \"end {name} $BAKE_CPUS\" >> {EVENTS}"
    )
}

#[test]
fn test_cores_come_back_when_a_command_exits_before_its_output_ends() {
    // One core: the second recipe starts only once the first gives its core back.
    let project = project(
        &["maxParallel: 1", "reservedThreads: 0"],
        &[
            ("one", &exit_holding_output("one")),
            ("two", &exit_holding_output("two")),
        ],
    );

    let output = output_within(start_bake(project.path(), "app:"), Duration::from_secs(30));

    assert!(output.status.success(), "{}", printed(&output));
    let events = events(&project.path().join("app").join(EVENTS));
    let (first, second) = if position(&events, "start one") < position(&events, "start two") {
        ("one", "two")
    } else {
        ("two", "one")
    };
    assert!(
        position(&events, &format!("start {second}"))
            < position(&events, &format!("drained {first}")),
        "{second} waited for the output of {first} to end: {events:?}"
    );
}

#[test]
fn test_fast_fail_stops_siblings_while_the_failed_command_holds_its_output_open() {
    // "lint" fails once "test" runs, leaving a child that holds its output open for 60 s.
    let lint = "i=0\nwhile [ ! -s test.pid ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done\n\
                sleep 60 & echo $! > lint-child.pid\n\
                echo lint output\n\
                exit 1";
    let project = project(
        &["fastFail: true", "maxParallel: 2", "reservedThreads: 0"],
        &[
            ("lint", lint),
            (
                "test",
                "sleep 60 & echo $! > child.pid\necho $$ > test.pid\nwait",
            ),
        ],
    );
    let started = Instant::now();
    let bake = start_bake(project.path(), "app:");
    let _leftovers = Leftovers::new(
        &bake,
        project.path(),
        &["test.pid", "child.pid", "lint-child.pid"],
    );
    let test = pid_in(project.path(), "test.pid");
    let child = pid_in(project.path(), "child.pid");
    let lint_child = pid_in(project.path(), "lint-child.pid");

    let output = output_within(bake, Duration::from_secs(20));
    let elapsed = started.elapsed();

    let text = printed(&output);
    assert_eq!(output.status.code(), Some(1), "{text}");
    assert!(
        text.contains("Recipe app:lint failed with exit code 1"),
        "{text}"
    );
    assert!(
        elapsed < Duration::from_secs(15),
        "bake took {elapsed:?} to stop"
    );
    let log = std::fs::read_to_string(project.path().join(".bake/logs/app.lint.log")).unwrap();
    assert_eq!(log, "lint output\n");
    assert!(gone(test), "test outlived bake");
    assert!(gone(child), "test's background child outlived bake");
    assert!(gone(lint_child), "lint's background child outlived bake");
}

/// The `(granted, used)` figures of `recipe` in the CPU grants table of `text`, if listed.
fn cpu_grant_line<'a>(text: &'a str, recipe: &str) -> Option<(&'a str, &'a str)> {
    let mut table = text
        .lines()
        .skip_while(|line| *line != "CPU grants:")
        .skip(1);
    table.find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        match fields.as_slice() {
            [name, "granted", granted, "used", used] if *name == recipe => Some((*granted, *used)),
            _ => None,
        }
    })
}

#[test]
fn test_the_summary_shows_the_grant_and_the_cores_used_to_the_commands_exit() {
    // Two busy loops for 1 s, then a child that holds the output open for 3 s after the
    // command exits, which must not count as wall time.
    let busy = "sh -c 'while :; do :; done' & a=$!\n\
                sh -c 'while :; do :; done' & b=$!\n\
                sleep 1\n\
                kill $a $b\n\
                wait $a $b || true\n\
                sleep 3 &";
    let project = project_with_cookbook(
        &["maxParallel: 2", "reservedThreads: 0"],
        &recipe("busy", &["cpus: 2"], busy),
    );

    let output = output_within(
        start_bake(project.path(), "app:busy"),
        Duration::from_secs(30),
    );

    let text = printed(&output);
    assert!(output.status.success(), "{text}");
    let (granted, used) = cpu_grant_line(&text, "app:busy").unwrap_or_else(|| panic!("{text}"));
    let expected = 2.min(cores());
    assert_eq!(granted, expected.to_string(), "{text}");
    let used: f64 = used.parse().unwrap_or_else(|_| panic!("{text}"));
    assert!(
        (0.75 * f64::from(expected)..=2.2).contains(&used),
        "used {used} of {expected}: {text}"
    );
}

#[test]
fn test_a_run_with_no_cpu_requests_prints_no_cpu_table() {
    let names: Vec<String> = (0..6).map(|i| format!("r{i}")).collect();
    let recipes: Vec<(&str, &str)> = names.iter().map(|name| (name.as_str(), "true")).collect();
    let project = project(&["maxParallel: 4", "reservedThreads: 0"], &recipes);

    let output = output_within(start_bake(project.path(), "app:"), Duration::from_secs(30));

    let text = printed(&output);
    assert!(output.status.success(), "{text}");
    assert!(!text.contains("CPU grants"), "{text}");
    assert!(!text.contains("granted"), "{text}");
}

#[test_case(true ; "fast fail")]
#[test_case(false ; "no fast fail")]
fn test_a_failed_run_still_prints_the_cpu_table(fast_fail: bool) {
    let project = project_with_cookbook(
        &[
            &format!("fastFail: {fast_fail}"),
            "maxParallel: 2",
            "reservedThreads: 0",
        ],
        &(recipe("big", &["cpus: 2"], "true")
            + &recipe("bad", &["dependencies: [big]", "cpus: 2"], "exit 1")),
    );

    let output = output_within(start_bake(project.path(), "app:"), Duration::from_secs(30));

    let text = printed(&output);
    assert!(!output.status.success(), "{text}");
    // Both the recipe that succeeded and the one whose command failed are listed.
    for name in ["app:big", "app:bad"] {
        let (granted, _) = cpu_grant_line(&text, name).unwrap_or_else(|| panic!("{text}"));
        assert_eq!(granted, 2.min(cores()).to_string(), "{text}");
    }
}

#[test]
fn test_a_cached_recipe_is_not_listed_in_the_cpu_table() {
    let project = project_with_cookbook(
        &["maxParallel: 2", "reservedThreads: 0"],
        &recipe(
            "big",
            &["cpus: 2", "cache:", "  outputs: []"],
            "echo ran >> runs.txt",
        ),
    );
    let first = output_within(
        start_bake(project.path(), "app:big"),
        Duration::from_secs(30),
    );
    let first_text = printed(&first);
    assert!(first.status.success(), "{first_text}");
    assert!(
        cpu_grant_line(&first_text, "app:big").is_some(),
        "{first_text}"
    );

    let second = output_within(
        start_bake(project.path(), "app:big"),
        Duration::from_secs(30),
    );

    let text = printed(&second);
    assert!(second.status.success(), "{text}");
    let runs = std::fs::read_to_string(project.path().join("app/runs.txt")).unwrap();
    assert_eq!(runs, "ran\n", "the second run was not a cache hit");
    assert!(!text.contains("CPU grants"), "{text}");
}

#[test]
fn test_a_cancelled_run_prints_no_cpu_table() {
    let project = project_with_cookbook(
        &["maxParallel: 2", "reservedThreads: 0"],
        &recipe("big", &["cpus: 2"], "echo $$ > big.pid\nsleep 60"),
    );
    let bake = start_bake(project.path(), "app:big");
    let _leftovers = Leftovers::new(&bake, project.path(), &["big.pid"]);
    pid_in(project.path(), "big.pid");
    // SAFETY: kill has no memory-safety preconditions.
    assert_eq!(
        unsafe { libc::kill(bake.id() as libc::pid_t, libc::SIGINT) },
        0
    );

    let output = output_within(bake, Duration::from_secs(20));

    let text = printed(&output);
    assert!(text.contains("cancelled by user"), "{text}");
    assert!(!text.contains("CPU grants"), "{text}");
}
