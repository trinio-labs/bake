use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use bytes::Bytes;
use test_case::test_case;

use bake::{
    baker,
    cache::{
        Cache, CacheConfig,
        cas::{BlobHash, BlobStore, LocalBlobStore},
    },
};

mod common;

async fn build_cache(project: &Arc<bake::project::BakeProject>) -> Cache {
    let cache_root = project.get_project_bake_path().join("cache");
    Cache::local(
        cache_root,
        project.root_path.clone(),
        bake::cache::CacheConfig::default(),
    )
    .await
    .unwrap()
}

fn create_test_project() -> bake::project::BakeProject {
    let mut project = common::TestProjectBuilder::new()
        .with_cookbook("foo", &["build", "test"])
        .with_cookbook("bar", &["build", "test"])
        .build();

    project
        .cookbooks
        .get_mut("foo")
        .unwrap()
        .recipes
        .get_mut("test")
        .unwrap()
        .run = String::from("echo 'Running foo:test'");

    project
        .cookbooks
        .get_mut("bar")
        .unwrap()
        .recipes
        .get_mut("test")
        .unwrap()
        .run = String::from("echo 'Running bar:test'");

    project
}

/// The capacity `bake` runs a project with when no `BAKE_CPUS` is inherited.
fn capacity(project: &bake::project::BakeProject) -> usize {
    project.config.effective_max_parallel()
}

// Helper to get execution plan with proper context
fn get_execution_plan(
    project: &mut bake::project::BakeProject,
    pattern: Option<&str>,
    use_regex: bool,
    tags: &[String],
) -> anyhow::Result<Vec<Vec<bake::project::Recipe>>> {
    use indexmap::IndexMap;
    let context = project.build_variable_context(&IndexMap::new());
    project.get_recipes_for_execution(pattern, use_regex, tags, None, &context)
}

#[tokio::test]
async fn test_run_all_recipes() {
    let mut project = create_test_project();
    let execution_plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    let project = Arc::new(project);
    let cache = build_cache(&project).await;
    let result = baker::bake(
        project.clone(),
        cache,
        execution_plan,
        false,
        capacity(&project),
        None,
    )
    .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_run_bar_recipes_only() {
    let mut project = create_test_project();
    project.config.verbose = true;
    let execution_plan = get_execution_plan(&mut project, Some("bar:"), false, &[]).unwrap();
    let project = Arc::new(project);
    let cache = build_cache(&project).await;
    let result = baker::bake(
        project.clone(),
        cache,
        execution_plan,
        false,
        capacity(&project),
        None,
    )
    .await;
    assert!(result.is_ok());
}

#[tokio::test]
async fn test_recipe_failure_handling() {
    let mut project = create_test_project();

    // Modify bar:test to fail
    project
        .cookbooks
        .get_mut("bar")
        .unwrap()
        .recipes
        .get_mut("test")
        .unwrap()
        .run = String::from("false; echo 'bar:test failed intentionally!'");

    // Modify bar:build to depend on bar:test
    project
        .cookbooks
        .get_mut("bar")
        .unwrap()
        .recipes
        .get_mut("build")
        .unwrap()
        .dependencies = Some(vec!["bar:test".to_string()]);

    // Repopulate the graph after modifying dependencies
    project
        .recipe_dependency_graph
        .populate_from_cookbooks(&project.cookbooks)
        .expect("Failed to repopulate dependency graph");

    let execution_plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    let project = Arc::new(project);
    let cache = build_cache(&project).await;
    let result = baker::bake(
        project.clone(),
        cache,
        execution_plan,
        false,
        capacity(&project),
        None,
    )
    .await;
    assert!(result.is_err());
}

#[test_case("foo:", &["foo:build", "foo:test"]; "filter_by_cookbook")]
#[test_case(":build", &["bar:build", "foo:build"]; "filter_by_recipe_name")]
fn test_recipe_filtering(pattern: &str, expected: &[&str]) {
    let mut project = create_test_project();
    let execution_plan = get_execution_plan(&mut project, Some(pattern), false, &[]).unwrap();

    // Flatten execution plan to get all recipe FQNs
    let recipe_fqns: Vec<String> = execution_plan
        .into_iter()
        .flatten()
        .map(|r| r.full_name())
        .collect();

    // Check that all expected recipes are present
    for expected_fqn in expected {
        assert!(
            recipe_fqns.contains(&expected_fqn.to_string()),
            "Expected recipe {} to be in execution plan",
            expected_fqn
        );
    }
}

/// Blob store whose reads stall, standing in for a slow remote cache. It also records the
/// highest number of reads that were ever in flight together.
struct SlowBlobStore {
    inner: LocalBlobStore,
    delay: Duration,
    in_flight: AtomicUsize,
    peak_in_flight: Arc<AtomicUsize>,
}

#[async_trait]
impl BlobStore for SlowBlobStore {
    async fn contains(&self, hash: &BlobHash) -> anyhow::Result<bool> {
        self.inner.contains(hash).await
    }

    async fn get(&self, hash: &BlobHash) -> anyhow::Result<Bytes> {
        let now = self.in_flight.fetch_add(1, Ordering::SeqCst) + 1;
        self.peak_in_flight.fetch_max(now, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        let result = self.inner.get(hash).await;
        self.in_flight.fetch_sub(1, Ordering::SeqCst);
        result
    }

    async fn put(&self, content: Bytes) -> anyhow::Result<BlobHash> {
        self.inner.put(content).await
    }

    async fn delete(&self, hash: &BlobHash) -> anyhow::Result<()> {
        self.inner.delete(hash).await
    }

    async fn size(&self, hash: &BlobHash) -> anyhow::Result<Option<u64>> {
        self.inner.size(hash).await
    }

    async fn list(&self) -> anyhow::Result<Vec<BlobHash>> {
        self.inner.list().await
    }
}

async fn build_slow_cache(
    project: &Arc<bake::project::BakeProject>,
    delay: Duration,
    config: CacheConfig,
) -> (Cache, Arc<AtomicUsize>) {
    let cache_root = project.get_project_bake_path().join("cache");
    let inner = LocalBlobStore::new(cache_root.join("cas/blobs"));
    inner.init().await.unwrap();
    let peak_in_flight = Arc::new(AtomicUsize::new(0));
    let cache = Cache::with_blob_store(
        cache_root,
        project.root_path.clone(),
        config,
        Arc::new(SlowBlobStore {
            inner,
            delay,
            in_flight: AtomicUsize::new(0),
            peak_in_flight: peak_in_flight.clone(),
        }),
    )
    .await
    .unwrap();
    (cache, peak_in_flight)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_cache_lookups_do_not_hold_execution_permits() {
    const RESTORE_DELAY: Duration = Duration::from_secs(1);
    const CACHED_RECIPES: usize = 4;

    let cached_names: Vec<String> = (0..CACHED_RECIPES).map(|i| format!("cached{i}")).collect();
    let mut recipe_names: Vec<&str> = cached_names.iter().map(String::as_str).collect();
    recipe_names.push("uncached");

    let mut builder = common::TestProjectBuilder::new().with_cookbook("foo", &recipe_names);
    for name in &cached_names {
        builder = builder.with_recipe_cache_outputs(&format!("foo:{name}"), vec![]);
    }
    let mut project = builder.build();
    // A single execution slot: if lookups held it, the cached recipes would restore one at a time.
    project.config.max_parallel = 1;
    project.config.reserved_threads = 0;

    let plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    let project = Arc::new(project);

    // The first bake misses and populates the cache; nothing is read from the blob store.
    let (cache, _) = build_slow_cache(&project, RESTORE_DELAY, CacheConfig::default()).await;
    baker::bake(
        project.clone(),
        cache,
        plan.clone(),
        false,
        capacity(&project),
        None,
    )
    .await
    .unwrap();

    let (cache, _) = build_slow_cache(&project, RESTORE_DELAY, CacheConfig::default()).await;
    let started = Instant::now();
    baker::bake(
        project.clone(),
        cache,
        plan,
        false,
        capacity(&project),
        None,
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();

    // Every hit reads two blobs (stdout and stderr), so one restore costs twice the delay and
    // four of them serialized behind the permit would cost eight times the delay.
    let serialized = RESTORE_DELAY * 2 * CACHED_RECIPES as u32;
    assert!(
        elapsed < serialized / 2,
        "cache lookups appear to be serialized behind execution permits: {elapsed:?} (serialized would be {serialized:?})"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_cache_transfers_share_one_limit() {
    const CACHED_RECIPES: usize = 4;

    let cached_names: Vec<String> = (0..CACHED_RECIPES).map(|i| format!("cached{i}")).collect();
    let recipe_names: Vec<&str> = cached_names.iter().map(String::as_str).collect();

    let mut builder = common::TestProjectBuilder::new().with_cookbook("foo", &recipe_names);
    for name in &cached_names {
        builder = builder.with_recipe_cache_outputs(&format!("foo:{name}"), vec![]);
    }
    let mut project = builder.build();
    // Room for every recipe to look up its outputs at once; the cache's own limit, not the
    // execution permits, is what has to hold the transfers down.
    project.config.max_parallel = CACHED_RECIPES;
    project.config.reserved_threads = 0;

    let plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    let project = Arc::new(project);

    let one_at_a_time = CacheConfig {
        download_parallelism: 1,
        ..CacheConfig::default()
    };

    let (cache, _) = build_slow_cache(&project, Duration::ZERO, one_at_a_time.clone()).await;
    baker::bake(
        project.clone(),
        cache,
        plan.clone(),
        false,
        capacity(&project),
        None,
    )
    .await
    .unwrap();

    let (cache, peak_in_flight) =
        build_slow_cache(&project, Duration::from_millis(50), one_at_a_time).await;
    baker::bake(
        project.clone(),
        cache,
        plan,
        false,
        capacity(&project),
        None,
    )
    .await
    .unwrap();

    // Per-call semaphores would give each recipe its own budget of 1, so four restores would
    // overlap. One shared budget keeps it at a single read at a time.
    assert_eq!(
        peak_in_flight.load(Ordering::SeqCst),
        1,
        "concurrent blob reads exceeded the configured download_parallelism"
    );
}

/// Blob store standing in for a cache that answers slowly or fails. A lookup that finds no
/// local result asks it for the remote one: it waits `answer_delay`, notes `answered` in the
/// project's event log, and fails when `fail_lookups` is set. Every blob read waits
/// `read_delay` and notes `read` in the event log, and fails when `fail_reads` is set, so
/// restoring any hit fails.
struct ScriptedBlobStore {
    inner: LocalBlobStore,
    answer_delay: Duration,
    fail_lookups: bool,
    read_delay: Duration,
    fail_reads: bool,
    events: std::path::PathBuf,
}

#[async_trait]
impl BlobStore for ScriptedBlobStore {
    async fn contains(&self, hash: &BlobHash) -> anyhow::Result<bool> {
        self.inner.contains(hash).await
    }

    async fn get(&self, hash: &BlobHash) -> anyhow::Result<Bytes> {
        tokio::time::sleep(self.read_delay).await;
        self.note(b"read\n")?;
        if self.fail_reads {
            anyhow::bail!("blob read failed");
        }
        self.inner.get(hash).await
    }

    async fn put(&self, content: Bytes) -> anyhow::Result<BlobHash> {
        self.inner.put(content).await
    }

    async fn delete(&self, hash: &BlobHash) -> anyhow::Result<()> {
        self.inner.delete(hash).await
    }

    async fn size(&self, hash: &BlobHash) -> anyhow::Result<Option<u64>> {
        self.inner.size(hash).await
    }

    async fn list(&self) -> anyhow::Result<Vec<BlobHash>> {
        self.inner.list().await
    }

    async fn get_manifest(&self, _key: &str) -> anyhow::Result<Option<Bytes>> {
        tokio::time::sleep(self.answer_delay).await;
        self.note(b"answered\n")?;
        if self.fail_lookups {
            anyhow::bail!("remote lookup failed");
        }
        Ok(None)
    }
}

impl ScriptedBlobStore {
    fn note(&self, event: &[u8]) -> std::io::Result<()> {
        let mut events = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.events)?;
        std::io::Write::write_all(&mut events, event)
    }
}

async fn build_scripted_cache(
    project: &Arc<bake::project::BakeProject>,
    answer_delay: Duration,
    fail_lookups: bool,
    read_delay: Duration,
    fail_reads: bool,
) -> Cache {
    let cache_root = project.get_project_bake_path().join("cache");
    let inner = LocalBlobStore::new(cache_root.join("cas/blobs"));
    inner.init().await.unwrap();
    Cache::with_blob_store(
        cache_root,
        project.root_path.clone(),
        CacheConfig::default(),
        Arc::new(ScriptedBlobStore {
            inner,
            answer_delay,
            fail_lookups,
            read_delay,
            fail_reads,
            events: project.root_path.join(common::EVENTS),
        }),
    )
    .await
    .unwrap()
}

/// Bakes every recipe of `project` with a process capacity of `capacity` and returns the
/// event log its recipes and cache wrote.
async fn bake_logged(
    project: bake::project::BakeProject,
    cache: impl AsyncFnOnce(&Arc<bake::project::BakeProject>) -> Cache,
    capacity: usize,
) -> Vec<String> {
    let mut project = project;
    let plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    let project = Arc::new(project);
    let events = project.root_path.join(common::EVENTS);
    let _ = std::fs::remove_file(&events);
    let cache = cache(&project).await;
    baker::bake(project, cache, plan, false, capacity, None)
        .await
        .unwrap();
    common::events(&events)
}

// A lookup that fails is a miss, like a recipe with caching off; either way the two ranged
// misses are released together by the level's last answer.
#[test_case(false ; "caching off")]
#[test_case(true ; "failed lookups")]
#[tokio::test]
async fn test_ranged_misses_of_a_level_are_sized_together(cached: bool) {
    let mut builder = common::TestProjectBuilder::new()
        .with_cookbook("foo", &["a", "b"])
        .with_recipe_run("foo:a", &common::logged_run("a", 0.0))
        .with_recipe_run("foo:b", &common::logged_run("b", 0.0))
        .with_recipe_cpus("foo:a", "{min: 1, max: 9}")
        .with_recipe_cpus("foo:b", "{min: 5, max: 9}");
    if cached {
        builder = builder
            .with_recipe_cache_outputs("foo:a", vec![])
            .with_recipe_cache_outputs("foo:b", vec![]);
    }

    let events = bake_logged(
        builder.build(),
        async |project| {
            build_scripted_cache(project, Duration::ZERO, true, Duration::ZERO, false).await
        },
        9,
    )
    .await;

    assert_eq!(
        (common::cpus_of(&events, "a"), common::cpus_of(&events, "b")),
        (4, 5),
        "{events:?}"
    );
}

// "build" is a cache miss answered after 2 s; "lint" has caching off. Under 9 cores a range
// whose floor reaches the capacity is fixed, whether its ceiling is declared or supplied.
#[test_case(None, true ; "a fixed miss starts before")]
#[test_case(Some("{min: 9, max: 12}"), true ; "a range lowered to fixed starts before")]
#[test_case(Some("{min: 9}"), true ; "a range with a supplied ceiling equal to its floor starts before")]
#[test_case(Some("{min: 1, max: 9}"), false ; "a ranged miss starts after")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_miss_and_a_slow_sibling_cache_answer(cpus: Option<&str>, before: bool) {
    let mut builder = common::TestProjectBuilder::new()
        .with_cookbook("foo", &["build", "lint"])
        .with_recipe_run("foo:build", &common::logged_run("build", 0.0))
        .with_recipe_run("foo:lint", &common::logged_run("lint", 0.0))
        .with_recipe_cache_outputs("foo:build", vec![]);
    if let Some(cpus) = cpus {
        builder = builder.with_recipe_cpus("foo:lint", cpus);
    }

    let events = bake_logged(
        builder.build(),
        async |project| {
            build_scripted_cache(
                project,
                Duration::from_secs(2),
                false,
                Duration::ZERO,
                false,
            )
            .await
        },
        9,
    )
    .await;

    let started = common::position(&events, "start lint");
    let answered = common::position(&events, "answered");
    assert_eq!(started < answered, before, "{events:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_ranged_miss_starts_while_a_hit_is_still_being_restored() {
    // "docs" is a hit whose blob reads each take 2 s; "test" (1 to 9) has caching off. The
    // hit's answer releases "test", which takes all 9 cores before any blob of "docs" is read.
    let project = common::TestProjectBuilder::new()
        .with_cookbook("foo", &["docs", "test"])
        .with_recipe_run("foo:docs", &common::logged_run("docs", 0.0))
        .with_recipe_run("foo:test", &common::logged_run("test", 0.0))
        .with_recipe_cpus("foo:test", "{min: 1, max: 9}")
        .with_recipe_cache_outputs("foo:docs", vec![])
        .build();
    let fresh = async |project: &Arc<bake::project::BakeProject>| {
        build_scripted_cache(project, Duration::ZERO, false, Duration::ZERO, false).await
    };
    let slow_restores = async |project: &Arc<bake::project::BakeProject>| {
        build_scripted_cache(
            project,
            Duration::ZERO,
            false,
            Duration::from_secs(2),
            false,
        )
        .await
    };
    bake_logged(project.clone(), fresh, 9).await;

    let events = bake_logged(project, slow_restores, 9).await;

    assert!(
        common::position(&events, "start test") < common::position(&events, "read"),
        "{events:?}"
    );
    assert_eq!(common::cpus_of(&events, "test"), 9, "{events:?}");
    assert!(
        !events.iter().any(|e| e.starts_with("start docs")),
        "{events:?}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_failed_restore_runs_the_command_as_a_late_miss() {
    // "docs" is cached and "test" (1 to 9) has caching off, so "test" is sized once the
    // answer for "docs" arrives, and takes all 9 cores while "docs" is being restored.
    let project = common::TestProjectBuilder::new()
        .with_cookbook("foo", &["docs", "test"])
        .with_recipe_run("foo:docs", &common::logged_run("docs", 0.0))
        .with_recipe_run("foo:test", &common::logged_run("test", 1.0))
        .with_recipe_cpus("foo:test", "{min: 1, max: 9}")
        .with_recipe_cache_outputs("foo:docs", vec![])
        .build();
    let fresh = async |project: &Arc<bake::project::BakeProject>| {
        build_scripted_cache(project, Duration::ZERO, false, Duration::ZERO, false).await
    };
    let failing_restores = async |project: &Arc<bake::project::BakeProject>| {
        build_scripted_cache(project, Duration::ZERO, false, Duration::ZERO, true).await
    };
    bake_logged(project.clone(), fresh, 9).await;

    let mut events = bake_logged(project, failing_restores, 9).await;
    events.retain(|event| event != "read");

    // "test" runs once and keeps its 9 cores; "docs" starts only once they come back, and
    // bake returns only once its command has run.
    assert_eq!(
        events,
        ["start test 9", "end test 9", "start docs 1", "end docs 1"]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn test_a_command_that_fails_to_start_gives_its_cores_back() {
    // One core and no fast-fail: "a:gone" is admitted first, and "b:ok" can only start
    // once the core "a:gone" was granted comes back.
    let mut project = common::TestProjectBuilder::new()
        .with_cookbook("a", &["gone"])
        .with_cookbook("b", &["ok"])
        .with_recipe_run("b:ok", &common::logged_run("ok", 0.0))
        .build();
    project.config.fast_fail = false;
    // "a:gone" runs in a directory of its own, removed once the plan is made.
    let gone_dir = project.root_path.join("gone");
    std::fs::create_dir(&gone_dir).unwrap();
    let gone = project.cookbooks.get_mut("a").unwrap();
    gone.config_path = gone_dir.join("a.yml");
    gone.recipes.get_mut("gone").unwrap().config_path = gone_dir.join("a.yml");
    let plan = get_execution_plan(&mut project, None, false, &[]).unwrap();
    assert_eq!(
        plan.iter()
            .flatten()
            .map(|r| r.full_name())
            .collect::<Vec<_>>(),
        ["a:gone", "b:ok"]
    );
    std::fs::remove_dir(&gone_dir).unwrap();
    let project = Arc::new(project);
    let cache = build_cache(&project).await;

    let result = tokio::time::timeout(
        Duration::from_secs(10),
        baker::bake(project.clone(), cache, plan, false, 1, None),
    )
    .await
    .expect("bake did not finish within 10 s");

    let error = result.expect_err("bake succeeded").to_string();
    assert!(
        error.contains("Failed to spawn command for recipe 'a:gone'"),
        "{error}"
    );
    assert_eq!(
        common::events(&project.root_path.join(common::EVENTS)),
        ["start ok 1", "end ok 1"]
    );
}
