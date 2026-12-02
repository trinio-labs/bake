//! The coordinator of one bake process: which of its recipes may start, and with how many
//! cores.
//!
//! The level loop reports every event of a level to the [`Coordinator`]: each cache answer,
//! each failed restore, each command that ends, and a poll every so often while recipes wait
//! or the grant of an ended command is still in the ledger.
//! Each report runs one transaction against the machine ledger and returns the recipes to
//! start with their CPU grants. The ledger is the one shared by the bake processes of this OS
//! user, or one in memory that holds this process alone, without a machine limit, so the
//! process's capacity is all that bounds its grants. A process that loses the shared ledger
//! carries on with one in memory.
//
// Lifecycle of a recipe of the current level:
//
// | state \ event          | own cache answer | level's last cache answer | restore success | restore failure | sibling starts         | sibling ends     | command exits    | poll             | ledger busy | ledger lost | cancel      |
// |------------------------|------------------|---------------------------|-----------------|-----------------|------------------------|------------------|------------------|------------------|-------------|-------------|-------------|
// | awaiting cache answer  | (1)              | (2)                       | -               | -               | stays                  | stays            | -                | stays            | -           | stays       | gone        |
// | restoring              | -                | stays (3)                 | done (cached)   | late miss (4)   | stays                  | stays            | -                | stays            | -           | stays       | gone        |
// | ready, not sized       | -                | enters the queue (5)      | -               | -               | stays                  | stays            | -                | stays            | -           | stays       | gone        |
// | ready, no capacity     | -                | stays                     | -               | -               | stays                  | enters the queue if its floor fits (6) | - | stays       | stays (10)  | stays       | gone        |
// | waiting                | -                | -                         | -               | -               | ready, no capacity (7) | admitted if its floor fits | -      | admitted if its floor fits the free slots (11) | stays (10) | ready (12) | gone (13) |
// | running                | -                | -                         | -               | -               | grant unchanged        | grant unchanged  | grant released (8) | grant unchanged | grant unchanged | grant moved to memory (12) | stopped (9) |
// | done                   | -                | -                         | -               | -               | -                      | -                | -                | -                | -           | -           | -           |
// | failed                 | -                | -                         | -               | -               | -                      | -                | -                | -                | -           | -           | -           |
//
// "Enters the queue": the recipe is written to the ledger's waiters with a new sequence, and
// admission runs in the same transaction, so it is running, or waiting when the machine
// limit holds it back or a recipe admitted before it in that pass took the capacity its floor
// needs (7).
// (1) A hit is restored. A fixed miss, whose floor equals its ceiling lowered to the machine
//     limit, enters the queue at once. A ranged miss is ready, not sized, until the level's
//     last answer, and enters the queue at once when its own answer is that last one. A
//     recipe with caching off is a miss answered when the level starts; a failed lookup is a
//     miss.
// (2) Its own answer comes first, so the last answer of the level is its own (1).
// (3) A restore holds no capacity and the level's answers do not wait for it.
// (4) The recipe is a miss answered at the moment of the failure (1): a ranged one waits for
//     the answers still outstanding. No grant already made changes.
// (5) Every ranged miss the answer releases enters the queue in one transaction, so admission
//     sizes them together.
// (6) Capacity returns when a sibling's command exits.
// (7) Only when the sibling took the capacity its floor needs. The same transaction moves it
//     back to the ready list, behind the recipes that became ready before it and ahead of
//     those that became ready after it; it gets a new sequence when it enters the queue
//     again. A transaction also starts by moving back any waiter whose floor does not fit.
// (8) At exit, before the output is drained, logged and stored in the cache. The recipe is
//     done or failed once that ends, and the level ends when every recipe has. With fastFail
//     on, a non-zero exit cancels the run at once. Its cores count as free from the exit on;
//     its grant row is deleted by the first transaction that commits.
// (9) Its process group gets SIGTERM, then SIGKILL after the grace period. Its grant stays in
//     the ledger until every command has stopped, when the process leaves the ledger. A ledger
//     it cannot leave is warned about as lost, unless it already carried on without it.
// (10) "Ledger busy" is any event whose transaction found the shared ledger busy: nothing it
//     would have written is, and the next poll or event writes it. A recipe that became ready
//     stays ready and an exited command's cores stay free; no recipe starts. Polls run while
//     the exited command's grant row is still to delete.
// (11) Another process released slots, or left the ledger. The oldest waiter whose floor does
//     not fit may also start beyond the machine limit by idle admission (14).
// (12) "Ledger lost" is any event whose transaction failed otherwise. The process prints a
//     warning, leaves the shared ledger and carries on with one in memory holding the grants
//     of its running commands. Its waiters go back to the ready list in their queue order,
//     ahead of the recipes still on it, and the event runs again against the ledger in memory.
// (13) The waiter is deleted from the ledger first, retried while the ledger is busy, so no
//     other process waits behind it while the commands stop.
// (14) The process reads the machine's CPU counters only while it has a waiter in the shared
//     ledger: a committed transaction that leaves it one begins an idle window, and the first
//     transaction once the window has passed measures the idle cores over it, hands them to
//     admission and begins the next window. A measurement handed to a transaction that finds
//     the ledger busy goes to the next one instead. A window that began no later than the
//     latest idle admission by any process would be ignored, so it begins again. The window
//     and any measurement not yet handed on end with the last waiter, when the ledger is lost
//     and on cancel. Polls keep running while a recipe waits, so no timer of its own drives
//     the measurement.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use log::debug;

use super::idle::{
    Measurement, Snapshot, idle_cores, idle_window_from_env, logical_cpus, read_counters,
};
use super::ledger::{Handle, LedgerError, Transaction, wall_clock_ms};

/// How long a cancel waits before it tries again to withdraw its waiters from a busy ledger.
const CANCEL_RETRY: Duration = Duration::from_millis(10);

/// A recipe's CPU request, sized to its process's capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub recipe: String,
    pub floor: u32,
    pub ceiling: u32,
    /// Whether the request has a single size within the machine limit, so it needs no other
    /// recipe's cache answer before it is granted.
    pub fixed: bool,
}

/// A recipe admitted to run with a CPU grant of `cores`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub recipe: String,
    pub cores: u32,
}

/// This process's place in the machine ledger shared through `dir`, under the machine limit
/// it read at start.
#[derive(Debug)]
pub struct SharedLedger {
    pub handle: Handle,
    pub dir: PathBuf,
    pub machine_limit: u32,
}

/// The warning printed when the machine ledger in `dir` cannot be used because of `error`.
pub fn ledger_warning(dir: &Path, error: &LedgerError) -> String {
    let cause = match error {
        LedgerError::Busy => "it stayed busy".to_owned(),
        LedgerError::Failed(error) => format!("{error:#}"),
    };
    format!(
        "Warning: the machine ledger in {} cannot be used ({cause}); this run carries on without the machine limit.",
        dir.display()
    )
}

/// Decides when the recipes of one bake process start and with how many cores.
#[derive(Debug)]
pub struct Coordinator {
    handle: Handle,
    /// The directory of the shared ledger, while this process takes part in it.
    shared_dir: Option<PathBuf>,
    /// The most cores this process may grant at once.
    capacity: u32,
    /// Recipes of the current level whose cache answer has not arrived.
    unanswered: usize,
    /// Ranged misses waiting for the level's last cache answer before they can be sized.
    unsized_misses: Vec<Request>,
    /// The order the next recipe to become ready gets.
    next_ready: u64,
    queue: Queue,
    /// The warning about the lost shared ledger, until it is taken.
    warning: Option<String>,
    /// How long the CPU counters are watched for one idle measurement.
    idle_window: Duration,
    /// The idle window running while this process has a waiter in the shared ledger.
    window: Option<Window>,
    /// The latest idle measurement, until a committed transaction has handed it to admission.
    measured: Option<Measurement>,
}

/// An idle window: the CPU counters as it began, and when it began.
#[derive(Debug)]
struct Window {
    counters: Snapshot,
    /// Wall-clock time in milliseconds since the Unix epoch, read before the counters.
    began_ms: u64,
    began: Instant,
}

impl Window {
    /// A window beginning now, or `None` when the counters cannot be read.
    fn begin() -> Option<Window> {
        let began_ms = wall_clock_ms();
        let began = Instant::now();
        let counters = read_counters()
            .inspect_err(|error| debug!("Cannot read the CPU counters: {error}"))
            .ok()?;
        Some(Window {
            counters,
            began_ms,
            began,
        })
    }
}

/// The recipes of this process that the ledger records, or is about to. A transaction
/// changes a copy, which replaces this only once the transaction commits.
#[derive(Debug, Clone, Default)]
struct Queue {
    /// Ready recipes not in the ledger, because their floor did not fit the capacity left
    /// or no transaction has written them yet, keyed by the order in which they became ready.
    ready: BTreeMap<u64, Request>,
    /// This process's waiters in the ledger, by sequence, each with the order in which it
    /// became ready.
    waiting: BTreeMap<u64, (u64, Request)>,
    /// The CPU grant of each running command of this process.
    grants: BTreeMap<String, u32>,
    /// Recipes whose command ended while their grant row is still in the ledger.
    released: Vec<String>,
}

impl Coordinator {
    /// A coordinator over a ledger in memory that holds this process alone.
    pub fn new(capacity: u32) -> Self {
        Self::over(Handle::in_memory(capacity), None, capacity)
    }

    /// A coordinator taking part in the shared machine ledger.
    pub fn shared(capacity: u32, ledger: SharedLedger) -> Self {
        Self::over(ledger.handle, Some(ledger.dir), capacity)
    }

    fn over(handle: Handle, shared_dir: Option<PathBuf>, capacity: u32) -> Self {
        Coordinator {
            handle,
            shared_dir,
            capacity,
            unanswered: 0,
            unsized_misses: Vec::new(),
            next_ready: 0,
            queue: Queue::default(),
            warning: None,
            idle_window: idle_window_from_env(),
            window: None,
            measured: None,
        }
    }

    /// Starts a level in which `awaiting` recipes look up the cache and `misses`, the
    /// recipes with caching off, are misses from the start.
    pub fn start_level(&mut self, awaiting: usize, misses: Vec<Request>) -> Vec<Start> {
        self.unanswered = awaiting;
        self.make_ready(misses);
        self.transact()
    }

    /// Takes one cache answer of the current level: `Some` for a miss, `None` for a hit,
    /// which is restored without holding capacity.
    pub fn answered(&mut self, miss: Option<Request>) -> Vec<Start> {
        self.unanswered -= 1;
        self.make_ready(miss.into_iter().collect());
        self.transact()
    }

    /// Takes a hit whose restore failed, a miss as of now.
    pub fn restore_failed(&mut self, late_miss: Request) -> Vec<Start> {
        self.make_ready(vec![late_miss]);
        self.transact()
    }

    /// Takes the end of `recipe`'s command: it exited, or it never started. Its grant is
    /// released once; a recipe without a grant changes nothing.
    pub fn ended(&mut self, recipe: &str) -> Vec<Start> {
        if self.queue.grants.remove(recipe).is_some() {
            self.queue.released.push(recipe.to_owned());
        }
        self.transact()
    }

    /// Looks for slots that other processes freed.
    pub fn poll(&mut self) -> Vec<Start> {
        self.transact()
    }

    /// Withdraws every recipe that is not running, so none is admitted any more. The waiters
    /// are deleted from the ledger before this returns, retrying while the ledger is busy.
    pub fn cancel(&mut self) {
        while !self.queue.waiting.is_empty() {
            let waiting = &self.queue.waiting;
            let withdrawn = self.handle.transact(|tx| {
                waiting
                    .keys()
                    .try_for_each(|&sequence| tx.remove_waiter(sequence))
            });
            match withdrawn {
                Ok(()) => self.queue.waiting.clear(),
                Err(LedgerError::Busy) => std::thread::sleep(CANCEL_RETRY),
                // Leaving the shared ledger deleted the waiters.
                Err(error) => self.fall_back(error),
            }
        }
        self.window = None;
        self.measured = None;
        self.queue.ready.clear();
        self.unsized_misses.clear();
        self.unanswered = 0;
    }

    /// Stops taking part in the shared ledger, deleting this process's rows, once no command
    /// of this process runs any more. A ledger that cannot be left was lost, and is warned
    /// about unless this process already carried on without it.
    pub fn leave(&mut self) {
        let shared_dir = self.shared_dir.take();
        let handle = std::mem::replace(&mut self.handle, Handle::in_memory(self.capacity));
        if let Err(error) = handle.leave()
            && let Some(dir) = shared_dir
        {
            self.warning = Some(ledger_warning(&dir, &error));
        }
    }

    /// Whether no recipe of this process awaits an answer, waits to start or runs.
    pub fn is_idle(&self) -> bool {
        self.unanswered == 0
            && self.unsized_misses.is_empty()
            && self.queue.ready.is_empty()
            && self.queue.waiting.is_empty()
            && self.queue.grants.is_empty()
    }

    /// Whether a poll has work to do: a recipe of this process is ready or waiting to start,
    /// or the grant of a command that ended is still in the ledger, because the ledger was
    /// busy when the command ended.
    pub fn has_work_for_polls(&self) -> bool {
        !self.queue.ready.is_empty()
            || !self.queue.waiting.is_empty()
            || !self.queue.released.is_empty()
    }

    /// The recipes of this process waiting for machine slots: those still among its waiters
    /// after a committed transaction that included them. A recipe admitted in the transaction
    /// that queued it never is, and none is over a ledger in memory.
    pub fn waiting_recipes(&self) -> BTreeSet<String> {
        if self.shared_dir.is_none() {
            return BTreeSet::new();
        }
        self.queue
            .waiting
            .values()
            .map(|(_, request)| request.recipe.clone())
            .collect()
    }

    /// The warning to print about the shared ledger being lost, once.
    pub fn take_warning(&mut self) -> Option<String> {
        self.warning.take()
    }

    /// Adds to the ready list the misses that may be sized now: each fixed one, and every
    /// ranged one held so far once the level has no answer outstanding. The other ranged
    /// misses are held.
    fn make_ready(&mut self, misses: Vec<Request>) {
        let (mut eligible, ranged): (Vec<_>, Vec<_>) =
            misses.into_iter().partition(|request| request.fixed);
        self.unsized_misses.extend(ranged);
        if self.unanswered == 0 {
            eligible.append(&mut self.unsized_misses);
        }
        for request in eligible {
            self.queue.ready.insert(self.next_ready, request);
            self.next_ready += 1;
        }
    }

    /// One transaction against the ledger, returning the recipes admitted to start. A busy
    /// ledger starts nothing and keeps the queue for the next transaction; a lost one is
    /// replaced by one in memory, against which the transaction runs again.
    fn transact(&mut self) -> Vec<Start> {
        // A measurement outlives a busy ledger: the ledger checks it is still fresh.
        self.measured = self.measure().or(self.measured);
        let measurement = self.measured;
        let mut next = self.queue.clone();
        let capacity = self.capacity;
        match self.handle.transact(|tx| {
            let starts = next.admit(tx, capacity, measurement)?;
            Ok((starts, tx.idle_admitted_ms()?))
        }) {
            Ok((starts, idle_admitted_ms)) => {
                self.queue = next;
                self.measured = None;
                self.keep_window(idle_admitted_ms);
                starts
            }
            Err(LedgerError::Busy) => Vec::new(),
            Err(error) => {
                self.fall_back(error);
                self.transact()
            }
        }
    }

    /// The idle cores measured over the idle window once it has passed, from which a new
    /// window begins. `None` while the window runs, and when the counters cannot be read.
    fn measure(&mut self) -> Option<Measurement> {
        let window = self.window.as_ref()?;
        if window.began.elapsed() < self.idle_window {
            return None;
        }
        let cores = logical_cpus()
            .inspect_err(|error| debug!("Cannot count the logical CPUs: {error}"))
            .ok()?;
        let next = Window::begin()?;
        let measurement = Measurement {
            idle_cores: idle_cores(window.counters, next.counters, cores),
            window_began_ms: window.began_ms,
        };
        self.window = Some(next);
        Some(measurement)
    }

    /// After a committed transaction, keeps an idle window running while this process has a
    /// waiter in the shared ledger, and only then. A window that began no later than the
    /// latest idle admission, at `idle_admitted_ms`, would be ignored, so a new one begins.
    fn keep_window(&mut self, idle_admitted_ms: u64) {
        if self.shared_dir.is_none() || self.queue.waiting.is_empty() {
            self.window = None;
        } else if self
            .window
            .as_ref()
            .is_none_or(|window| window.began_ms <= idle_admitted_ms)
        {
            self.window = Window::begin();
        }
    }

    /// Carries on without the shared ledger after `error`: leaves it, so other processes stop
    /// counting this one, and replaces it with a ledger in memory holding the grants of the
    /// commands still running. The waiters go back to the ready list in their queue order,
    /// ahead of the recipes still on it.
    fn fall_back(&mut self, error: LedgerError) {
        if let Some(dir) = self.shared_dir.take() {
            self.warning = Some(ledger_warning(&dir, &error));
        }
        self.window = None;
        let queue = &mut self.queue;
        let running: u32 = queue.grants.values().sum();
        let mut in_memory = Handle::in_memory(self.capacity - running);
        in_memory
            .transact(|tx| {
                queue
                    .grants
                    .iter()
                    .try_for_each(|(recipe, &cores)| tx.add_grant(recipe, cores))
            })
            .expect("a ledger in memory never fails");
        let shared = std::mem::replace(&mut self.handle, in_memory);
        if let Err(error) = shared.leave() {
            debug!("Leaving the machine ledger: {error}");
        }
        // Waiters keep their queue order, ahead of the recipes that never entered the queue.
        let waiters = std::mem::take(&mut queue.waiting).into_values();
        let ready = std::mem::take(&mut queue.ready).into_values();
        for request in waiters.map(|(_, request)| request).chain(ready) {
            queue.ready.insert(self.next_ready, request);
            self.next_ready += 1;
        }
        queue.released.clear();
    }
}

impl Queue {
    /// The steps of one transaction after the ledger's own sweep, with this process's idle
    /// measurement if one is due. Returns the recipes admitted to start.
    fn admit(
        &mut self,
        tx: &mut Transaction<'_>,
        capacity: u32,
        measurement: Option<Measurement>,
    ) -> Result<Vec<Start>, LedgerError> {
        // 2. The grants of the commands that ended are deleted, restoring their capacity.
        if !self.released.is_empty() {
            for recipe in std::mem::take(&mut self.released) {
                tx.remove_grant(&recipe)?;
            }
            tx.set_capacity_left(self.capacity_left(capacity))?;
        }

        // 3. Waiters whose floor no longer fits the capacity left return to the ready list.
        self.withdraw_unfit_waiters(tx, capacity)?;

        // 4. Ready recipes whose floor fits the capacity left enter the queue in the order in
        //    which they became ready, all in this one transaction.
        let capacity_left = self.capacity_left(capacity);
        let entering: Vec<u64> = self
            .ready
            .iter()
            .filter(|(_, request)| request.floor <= capacity_left)
            .map(|(&ready_order, _)| ready_order)
            .collect();
        for ready_order in entering {
            if let Some(request) = self.ready.remove(&ready_order) {
                let sequence = tx.add_waiter(&request.recipe, request.floor, request.ceiling)?;
                self.waiting.insert(sequence, (ready_order, request));
            }
        }

        // 5. Admission, by idle admission too when the measurement allows. A waiter passed over
        //    because a recipe admitted before it took the capacity its floor needs returns to
        //    the ready list, so it waits behind the recipes that became ready before it.
        let mut starts = Vec::new();
        for admission in tx.admit(measurement)? {
            let Some((_, request)) = self.waiting.remove(&admission.sequence) else {
                continue;
            };
            tx.remove_waiter(admission.sequence)?;
            tx.add_grant(&request.recipe, admission.cores)?;
            self.grants.insert(request.recipe.clone(), admission.cores);
            starts.push(Start {
                recipe: request.recipe,
                cores: admission.cores,
            });
        }
        tx.set_capacity_left(self.capacity_left(capacity))?;
        self.withdraw_unfit_waiters(tx, capacity)?;
        Ok(starts)
    }

    /// Moves every waiter whose floor does not fit the capacity left back to the ready list,
    /// at its place by the order in which it became ready.
    fn withdraw_unfit_waiters(
        &mut self,
        tx: &mut Transaction<'_>,
        capacity: u32,
    ) -> Result<(), LedgerError> {
        let capacity_left = self.capacity_left(capacity);
        let unfit: Vec<u64> = self
            .waiting
            .iter()
            .filter(|(_, (_, request))| request.floor > capacity_left)
            .map(|(&sequence, _)| sequence)
            .collect();
        for sequence in unfit {
            tx.remove_waiter(sequence)?;
            if let Some((ready_order, request)) = self.waiting.remove(&sequence) {
                self.ready.insert(ready_order, request);
            }
        }
        Ok(())
    }

    /// The cores this process may still grant.
    fn capacity_left(&self, capacity: u32) -> u32 {
        capacity - self.grants.values().sum::<u32>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use tempfile::TempDir;
    use test_case::test_case;

    fn request(recipe: &str, floor: u32, ceiling: u32) -> Request {
        Request {
            recipe: recipe.to_owned(),
            floor,
            ceiling,
            fixed: floor == ceiling,
        }
    }

    fn starts(expected: &[(&str, u32)]) -> Vec<Start> {
        expected
            .iter()
            .map(|&(recipe, cores)| Start {
                recipe: recipe.to_owned(),
                cores,
            })
            .collect()
    }

    fn ready(coordinator: &Coordinator) -> Vec<&str> {
        coordinator
            .queue
            .ready
            .values()
            .map(|request| request.recipe.as_str())
            .collect()
    }

    fn waiting(coordinator: &Coordinator) -> Vec<&str> {
        coordinator
            .queue
            .waiting
            .values()
            .map(|(_, request)| request.recipe.as_str())
            .collect()
    }

    /// A coordinator of `capacity` taking part in the ledger shared through `dir` under
    /// `machine_limit`.
    fn shared(dir: &TempDir, machine_limit: u32, capacity: u32) -> Coordinator {
        let handle = Handle::open(dir.path(), machine_limit, 1.0, capacity).unwrap();
        Coordinator::shared(
            capacity,
            SharedLedger {
                handle,
                dir: dir.path().to_owned(),
                machine_limit,
            },
        )
    }

    fn raw(dir: &TempDir) -> Connection {
        Connection::open(dir.path().join("machine.db")).unwrap()
    }

    /// Every grant row in the shared ledger, as (recipe, cores).
    fn grant_rows(dir: &TempDir) -> Vec<(String, u32)> {
        raw(dir)
            .prepare("SELECT recipe, cores FROM grants ORDER BY recipe")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn count(dir: &TempDir, table: &str) -> i64 {
        raw(dir)
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn a_fixed_miss_starts_at_its_own_answer_and_a_ranged_one_at_the_last_answer() {
        let mut coordinator = Coordinator::new(9);
        assert_eq!(coordinator.start_level(3, Vec::new()), starts(&[]));

        let ranged = coordinator.answered(Some(request("test", 1, 9)));
        let fixed = coordinator.answered(Some(request("lint", 1, 1)));
        let last = coordinator.answered(None);

        assert_eq!(
            ranged,
            starts(&[]),
            "a ranged miss started before the last answer"
        );
        assert_eq!(fixed, starts(&[("lint", 1)]));
        assert_eq!(last, starts(&[("test", 8)]));
    }

    // "a" (1 to 9) and "b" (5 to 9) have caching off, so they are misses when the level
    // starts. A fixed miss "c" starts at its own answer and holds 1 core when they are sized.
    #[test_case(0, &[], &[("a", 4), ("b", 5)] ; "no answer outstanding")]
    #[test_case(1, &[None], &[("a", 4), ("b", 5)] ; "released by a hit")]
    #[test_case(2, &[Some(("c", 1, 1)), None], &[("c", 1), ("a", 3), ("b", 5)] ; "released by a hit after a fixed miss")]
    fn ranged_misses_released_by_one_answer_are_sized_together(
        awaiting: usize,
        answers: &[Option<(&str, u32, u32)>],
        expected: &[(&str, u32)],
    ) {
        let mut coordinator = Coordinator::new(9);
        let mut started =
            coordinator.start_level(awaiting, vec![request("a", 1, 9), request("b", 5, 9)]);
        for answer in answers {
            started.extend(
                coordinator.answered(
                    answer.map(|(recipe, floor, ceiling)| request(recipe, floor, ceiling)),
                ),
            );
        }

        assert_eq!(started, starts(expected));
    }

    #[test]
    fn a_ranged_miss_answered_last_enters_with_the_ranged_misses_it_releases() {
        let mut coordinator = Coordinator::new(9);
        coordinator.start_level(1, vec![request("a", 1, 9)]);

        let started = coordinator.answered(Some(request("b", 5, 9)));

        assert_eq!(started, starts(&[("a", 4), ("b", 5)]));
    }

    #[test]
    fn a_waiter_passed_over_returns_to_the_ready_list_in_the_same_transaction() {
        let mut coordinator = Coordinator::new(4);
        // Both floors fit when they enter the queue; "x" is admitted first and takes 3.
        let first = coordinator.start_level(2, vec![request("x", 3, 3), request("y", 2, 2)]);

        assert_eq!(first, starts(&[("x", 3)]));
        assert_eq!(waiting(&coordinator), Vec::<&str>::new());
        assert_eq!(ready(&coordinator), ["y"]);
        assert_eq!(
            coordinator.answered(Some(request("z", 1, 1))),
            starts(&[("z", 1)])
        );
        assert_eq!(coordinator.ended("x"), starts(&[("y", 2)]));
    }

    #[test]
    fn a_waiter_passed_over_keeps_its_place_among_ready_recipes() {
        let mut coordinator = Coordinator::new(6);
        coordinator.start_level(3, vec![request("h", 1, 1), request("r", 2, 2)]);
        coordinator.answered(Some(request("y", 3, 4)));
        coordinator.answered(Some(request("z", 4, 5)));
        // The last answer makes "w", "y" and "z" ready, in that order, with 3 cores left:
        // "z" does not fit, and "w" takes the core "y" needed.
        let released = coordinator.answered(Some(request("w", 1, 1)));
        assert_eq!(released, starts(&[("w", 1)]));
        assert_eq!(ready(&coordinator), ["y", "z"]);

        // Both fit once "r" ends; "y" became ready first.
        let after_exit = coordinator.ended("r");

        assert_eq!(after_exit, starts(&[("y", 4)]));
        assert_eq!(ready(&coordinator), ["z"]);
    }

    #[test]
    fn a_waiter_passed_over_returns_behind_older_ready_recipes_when_a_command_exits_next() {
        let mut coordinator = Coordinator::new(7);
        // "a" takes 4; "r" became ready before "x" and "y" but its floor of 4 does not fit.
        let first = coordinator.start_level(
            1,
            vec![
                request("a", 4, 4),
                request("r", 4, 4),
                request("x", 2, 3),
                request("y", 2, 3),
            ],
        );
        assert_eq!(first, starts(&[("a", 4)]));
        // The last answer releases "x" and "y"; "x" takes the 3 cores "y" needed.
        assert_eq!(coordinator.answered(None), starts(&[("x", 3)]));

        let after_exit = coordinator.ended("a");

        assert_eq!(after_exit, starts(&[("r", 4)]));
        assert_eq!(ready(&coordinator), ["y"]);
    }

    #[test]
    fn a_ready_recipe_enters_the_queue_only_once_its_floor_fits() {
        let mut coordinator = Coordinator::new(4);
        assert_eq!(
            coordinator.start_level(1, vec![request("x", 4, 4)]),
            starts(&[("x", 4)])
        );

        let late = coordinator.restore_failed(request("y", 2, 2));

        assert_eq!(late, starts(&[]));
        assert_eq!(ready(&coordinator), ["y"]);
        assert_eq!(waiting(&coordinator), Vec::<&str>::new());
        assert_eq!(coordinator.ended("x"), starts(&[("y", 2)]));
    }

    #[test]
    fn a_late_miss_leaves_grants_already_made_unchanged() {
        let mut coordinator = Coordinator::new(9);
        coordinator.start_level(1, vec![request("test", 1, 9)]);
        assert_eq!(coordinator.answered(None), starts(&[("test", 9)]));

        let late = coordinator.restore_failed(request("docs", 1, 1));

        assert_eq!(late, starts(&[]));
        assert_eq!(
            coordinator.queue.grants,
            BTreeMap::from([("test".to_owned(), 9)])
        );
        assert_eq!(coordinator.ended("test"), starts(&[("docs", 1)]));
    }

    #[test]
    fn a_ranged_late_miss_waits_for_the_answers_still_outstanding() {
        let mut coordinator = Coordinator::new(9);
        coordinator.start_level(2, Vec::new());
        coordinator.answered(None);

        let late = coordinator.restore_failed(request("docs", 1, 9));
        let last = coordinator.answered(None);

        assert_eq!(late, starts(&[]));
        assert_eq!(last, starts(&[("docs", 9)]));
    }

    #[test]
    fn a_grant_is_released_once() {
        let mut coordinator = Coordinator::new(2);
        coordinator.start_level(0, vec![request("x", 2, 2)]);
        coordinator.ended("x");
        coordinator.ended("x");

        let started = coordinator.start_level(
            0,
            vec![request("a", 1, 1), request("b", 1, 1), request("c", 1, 1)],
        );

        assert_eq!(started, starts(&[("a", 1), ("b", 1)]));
        assert_eq!(ready(&coordinator), ["c"]);
    }

    #[test]
    fn cancel_withdraws_ready_recipes() {
        let mut coordinator = Coordinator::new(1);
        coordinator.start_level(1, vec![request("a", 1, 1), request("b", 1, 1)]);
        coordinator.restore_failed(request("c", 1, 1));

        coordinator.cancel();

        assert_eq!(coordinator.ended("a"), starts(&[]));
        assert!(coordinator.is_idle());
    }

    #[test]
    fn cancel_withdraws_ranged_misses_awaiting_the_last_answer() {
        let mut coordinator = Coordinator::new(4);
        coordinator.start_level(1, vec![request("r", 1, 4)]);

        coordinator.cancel();

        assert!(coordinator.is_idle());
    }

    #[test]
    fn grants_never_exceed_the_capacity() {
        let mut coordinator = Coordinator::new(3);
        let recipes: Vec<String> = (0..8).map(|i| format!("r{i}")).collect();
        let mut running: Vec<String> = Vec::new();
        let mut started = 0;
        let mut admit = |coordinator: &Coordinator, new: Vec<Start>, running: &mut Vec<String>| {
            started += new.len();
            running.extend(new.into_iter().map(|start| start.recipe));
            let total: u32 = coordinator.queue.grants.values().sum();
            assert!(total <= 3, "grants total {total}, above the capacity of 3");
        };

        let new = coordinator.start_level(
            0,
            recipes.iter().map(|recipe| request(recipe, 1, 1)).collect(),
        );
        admit(&coordinator, new, &mut running);
        assert_eq!(running.len(), 3);
        while let Some(recipe) = running.pop() {
            let new = coordinator.ended(&recipe);
            admit(&coordinator, new, &mut running);
        }

        assert_eq!(started, 8);
        assert!(coordinator.is_idle());
    }

    #[test]
    fn a_waiter_held_back_by_the_machine_limit_starts_on_a_poll_once_slots_are_free() {
        let dir = TempDir::new().unwrap();
        let mut other = Handle::open(dir.path(), 2, 1.0, 9).unwrap();
        other.transact(|tx| tx.add_grant("build", 2)).unwrap();
        let mut coordinator = shared(&dir, 2, 4);

        assert_eq!(
            coordinator.start_level(0, vec![request("test", 1, 1)]),
            starts(&[])
        );
        assert_eq!(waiting(&coordinator), ["test"]);
        assert!(coordinator.has_work_for_polls());
        other.transact(|tx| tx.remove_grant("build")).unwrap();

        assert_eq!(coordinator.poll(), starts(&[("test", 1)]));
        assert_eq!(grant_rows(&dir), [("test".to_owned(), 1)]);
        assert!(!coordinator.has_work_for_polls());
    }

    fn names(recipes: &[&str]) -> BTreeSet<String> {
        recipes.iter().map(|&recipe| recipe.to_owned()).collect()
    }

    #[test]
    fn a_recipe_admitted_in_the_transaction_that_queued_it_never_waits_for_machine_slots() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 2, 4);

        let started = coordinator.start_level(0, vec![request("a", 1, 1), request("b", 1, 1)]);

        assert_eq!(started, starts(&[("a", 1), ("b", 1)]));
        assert_eq!(coordinator.waiting_recipes(), names(&[]));
    }

    #[test]
    fn a_recipe_still_queued_after_a_transaction_waits_for_machine_slots_until_admitted() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 1, 3);

        coordinator.start_level(
            0,
            vec![request("a", 1, 1), request("b", 1, 1), request("c", 1, 1)],
        );

        assert_eq!(coordinator.waiting_recipes(), names(&["b", "c"]));
        assert_eq!(coordinator.ended("a"), starts(&[("b", 1)]));
        assert_eq!(coordinator.waiting_recipes(), names(&["c"]));
    }

    #[test]
    fn no_recipe_waits_for_machine_slots_once_the_shared_ledger_is_lost() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 1, 3);
        coordinator.start_level(
            0,
            vec![request("a", 1, 1), request("b", 1, 1), request("c", 1, 1)],
        );
        assert_eq!(coordinator.waiting_recipes(), names(&["b", "c"]));
        std::fs::remove_file(dir.path().join("machine.db")).unwrap();

        let started = coordinator.poll();

        assert!(coordinator.take_warning().is_some());
        assert_eq!(coordinator.waiting_recipes(), names(&[]));
        assert_eq!(started, starts(&[("b", 1), ("c", 1)]));
    }

    #[test]
    fn no_recipe_waits_for_machine_slots_over_a_ledger_in_memory() {
        let mut coordinator = Coordinator::new(1);

        coordinator.start_level(0, vec![request("a", 1, 1), request("b", 1, 1)]);

        assert_eq!(ready(&coordinator), ["b"]);
        assert_eq!(coordinator.waiting_recipes(), names(&[]));
    }

    #[test]
    fn a_busy_ledger_starts_nothing_and_loses_nothing() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 2, 2);
        assert_eq!(
            coordinator.start_level(2, vec![request("a", 1, 1)]),
            starts(&[("a", 1)])
        );
        let holder = raw(&dir);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        // "b" needs both slots, so it can start only once the grant of "a" is deleted.
        let answered = coordinator.answered(Some(request("b", 2, 2)));
        let ended = coordinator.ended("a");
        let rows_while_busy = grant_rows(&dir);
        holder.execute_batch("ROLLBACK").unwrap();
        let polled = coordinator.poll();

        assert_eq!(answered, starts(&[]));
        assert_eq!(
            ended,
            starts(&[]),
            "a start returned while the ledger was busy"
        );
        assert_eq!(rows_while_busy, [("a".to_owned(), 1)]);
        assert_eq!(polled, starts(&[("b", 2)]));
        assert_eq!(grant_rows(&dir), [("b".to_owned(), 2)]);
        assert_eq!(coordinator.take_warning(), None);
    }

    #[test]
    fn a_lost_ledger_mid_event_loses_nothing_and_is_left() {
        let dir = TempDir::new().unwrap();
        let mut other = Handle::open(dir.path(), 4, 1.0, 9).unwrap();
        let mut coordinator = shared(&dir, 4, 4);
        assert_eq!(
            coordinator.start_level(1, vec![request("a", 1, 1)]),
            starts(&[("a", 1)])
        );
        // Every grant written from now on fails, after admission has run.
        raw(&dir)
            .execute_batch(
                "CREATE TRIGGER refuse BEFORE INSERT ON grants
                 BEGIN SELECT RAISE(ABORT, 'refused'); END;",
            )
            .unwrap();

        // "b" (1 to 4) is sized against the 3 cores "a" leaves.
        let started = coordinator.answered(Some(request("b", 1, 4)));
        let after_exit = coordinator.ended("a");
        let warning = coordinator.take_warning();

        assert_eq!(started, starts(&[("b", 3)]));
        assert_eq!(after_exit, starts(&[]), "a command started twice");
        assert!(
            warning.as_ref().is_some_and(|warning| warning
                .contains(&dir.path().display().to_string())
                && warning.contains("without the machine limit")),
            "{warning:?}"
        );
        assert_eq!(coordinator.take_warning(), None);
        // Having left, the process holds back no waiter of another process with its grant.
        assert_eq!(count(&dir, "processes"), 1);
        assert_eq!(grant_rows(&dir), []);
        let admitted = other
            .transact(|tx| {
                tx.add_waiter("test", 4, 4)?;
                tx.admit(None)
            })
            .unwrap();
        assert_eq!(admitted.len(), 1);
    }

    #[test]
    fn a_lost_ledger_returns_waiters_to_the_ready_list_in_order() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 1, 3);
        coordinator.start_level(
            0,
            vec![request("a", 1, 1), request("b", 1, 1), request("c", 1, 1)],
        );
        assert_eq!(waiting(&coordinator), ["b", "c"]);
        std::fs::remove_file(dir.path().join("machine.db")).unwrap();

        // The capacity of 3 is all that bounds grants now.
        let started = coordinator.poll();

        assert_eq!(started, starts(&[("b", 1), ("c", 1)]));
        assert!(coordinator.take_warning().is_some());
    }

    #[test]
    fn a_lost_ledger_keeps_the_queue_order_of_waiters_that_became_ready_out_of_it() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 4, 4);
        coordinator.start_level(2, vec![request("x", 2, 2)]);
        // Another process holds a core and queues an older waiter that the free slots do not
        // fit, so every younger waiter stays queued behind it.
        let mut other = Handle::open(dir.path(), 4, 1.0, 4).unwrap();
        other
            .transact(|tx| {
                tx.add_grant("o", 1)?;
                tx.add_waiter("ow", 3, 3)
            })
            .unwrap();
        // `a` became ready first but does not fit the capacity left, so `b` enters the queue
        // first; `a` enters behind it once `x` ends.
        assert_eq!(coordinator.answered(Some(request("a", 4, 4))), starts(&[]));
        assert_eq!(coordinator.answered(Some(request("b", 2, 2))), starts(&[]));
        assert_eq!(coordinator.ended("x"), starts(&[]));
        assert_eq!(waiting(&coordinator), ["b", "a"]);
        std::fs::remove_file(dir.path().join("machine.db")).unwrap();

        let started = coordinator.poll();

        assert_eq!(started, starts(&[("b", 2)]));
        assert!(coordinator.take_warning().is_some());
    }

    #[test]
    fn cancel_withdraws_waiters_once_the_ledger_is_free() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 2, 4);
        coordinator.start_level(0, vec![request("a", 2, 2), request("b", 1, 1)]);
        assert_eq!(waiting(&coordinator), ["b"]);
        assert_eq!(count(&dir, "waiters"), 1);
        let holder = raw(&dir);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();
        let freed = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            holder.execute_batch("ROLLBACK").unwrap();
        });

        coordinator.cancel();
        freed.join().unwrap();

        assert_eq!(count(&dir, "waiters"), 0);
        assert!(!coordinator.has_work_for_polls());
        assert_eq!(coordinator.ended("a"), starts(&[]));
        assert!(coordinator.is_idle());
    }

    #[test]
    fn a_release_kept_while_the_ledger_is_busy_is_work_for_polls() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 2, 2);
        coordinator.start_level(0, vec![request("a", 1, 1), request("b", 1, 1)]);
        assert!(!coordinator.has_work_for_polls());
        let holder = raw(&dir);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let ended = coordinator.ended("a");
        let pending = coordinator.has_work_for_polls();
        holder.execute_batch("ROLLBACK").unwrap();
        let polled = coordinator.poll();

        assert_eq!(ended, starts(&[]));
        assert!(pending, "nothing would retry the release");
        assert_eq!(polled, starts(&[]));
        assert_eq!(grant_rows(&dir), [("b".to_owned(), 1)]);
        assert!(!coordinator.has_work_for_polls());
    }

    #[test]
    fn leaving_a_ledger_whose_database_was_deleted_warns() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 4, 4);
        coordinator.start_level(0, vec![request("a", 1, 1)]);
        coordinator.ended("a");
        std::fs::remove_file(dir.path().join("machine.db")).unwrap();

        coordinator.leave();

        let warning = coordinator.take_warning();
        assert!(
            warning
                .as_ref()
                .is_some_and(|warning| warning.contains(&dir.path().display().to_string())),
            "{warning:?}"
        );
    }

    #[test]
    fn a_ledger_lost_before_leaving_is_warned_about_once() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 1, 2);
        coordinator.start_level(0, vec![request("a", 1, 1), request("b", 1, 1)]);
        std::fs::remove_file(dir.path().join("machine.db")).unwrap();
        assert_eq!(coordinator.poll(), starts(&[("b", 1)]));
        assert!(coordinator.take_warning().is_some());

        coordinator.leave();

        assert_eq!(coordinator.take_warning(), None);
    }

    #[test]
    fn leaving_deletes_the_grants_of_this_process() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 4, 4);
        coordinator.start_level(0, vec![request("a", 2, 2)]);
        assert_eq!(grant_rows(&dir), [("a".to_owned(), 2)]);

        coordinator.leave();

        assert_eq!(grant_rows(&dir), []);
        assert_eq!(count(&dir, "processes"), 0);
    }

    #[test]
    fn no_idle_window_runs_without_a_waiter() {
        let dir = TempDir::new().unwrap();
        let mut coordinator = shared(&dir, 2, 4);

        coordinator.start_level(1, vec![request("a", 1, 1), request("b", 1, 1)]);
        coordinator.answered(Some(request("c", 3, 3)));

        assert_eq!(waiting(&coordinator), Vec::<&str>::new());
        assert_eq!(ready(&coordinator), ["c"]);
        assert!(coordinator.window.is_none());
    }

    /// A coordinator under limit 2 with a recipe waiting while another process holds both
    /// slots, and that other process's handle.
    fn waiting_behind_another(dir: &TempDir) -> (Coordinator, Handle) {
        let mut other = Handle::open(dir.path(), 2, 1.0, 9).unwrap();
        other.transact(|tx| tx.add_grant("build", 2)).unwrap();
        let mut coordinator = shared(dir, 2, 4);
        coordinator.start_level(0, vec![request("test", 1, 1)]);
        assert_eq!(waiting(&coordinator), ["test"]);
        assert!(coordinator.window.is_some());
        (coordinator, other)
    }

    #[test_case("admitted" ; "admitted")]
    #[test_case("cancel" ; "cancel")]
    #[test_case("lost" ; "ledger lost")]
    fn the_idle_window_ends_with_the_last_waiter(how: &str) {
        let dir = TempDir::new().unwrap();
        let (mut coordinator, mut other) = waiting_behind_another(&dir);
        coordinator.measured = Some(Measurement {
            idle_cores: 0,
            window_began_ms: 1,
        });

        match how {
            "admitted" => {
                other.transact(|tx| tx.remove_grant("build")).unwrap();
                assert_eq!(coordinator.poll(), starts(&[("test", 1)]));
            }
            "cancel" => coordinator.cancel(),
            _ => {
                std::fs::remove_file(dir.path().join("machine.db")).unwrap();
                assert_eq!(coordinator.poll(), starts(&[("test", 1)]));
            }
        }

        assert_eq!(waiting(&coordinator), Vec::<&str>::new());
        assert!(coordinator.window.is_none());
        assert!(coordinator.measured.is_none());
    }

    #[test]
    fn a_measurement_handed_to_a_busy_transaction_goes_to_the_next_one() {
        // Limit 1 and factor 2.0: another process holds the slot, so the waiter can start only
        // by idle admission.
        let dir = TempDir::new().unwrap();
        let mut other = Handle::open(dir.path(), 1, 2.0, 9).unwrap();
        other.transact(|tx| tx.add_grant("build", 1)).unwrap();
        let handle = Handle::open(dir.path(), 1, 2.0, 2).unwrap();
        let mut coordinator = Coordinator::shared(
            2,
            SharedLedger {
                handle,
                dir: dir.path().to_owned(),
                machine_limit: 1,
            },
        );
        coordinator.idle_window = Duration::MAX;
        assert_eq!(
            coordinator.start_level(0, vec![request("test", 1, 1)]),
            starts(&[])
        );
        // A measurement due when the ledger turns out busy.
        coordinator.measured = Some(Measurement {
            idle_cores: 4,
            window_began_ms: 1,
        });
        let holder = raw(&dir);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let busy = coordinator.poll();
        holder.execute_batch("ROLLBACK").unwrap();
        let next = coordinator.poll();

        assert_eq!(busy, starts(&[]));
        assert_eq!(next, starts(&[("test", 1)]));
        assert!(coordinator.measured.is_none());
    }

    #[test_case(true ; "an idle admission after the window began")]
    #[test_case(false ; "an idle admission before the window began")]
    fn a_window_begun_before_the_latest_idle_admission_begins_again(after: bool) {
        let dir = TempDir::new().unwrap();
        let (mut coordinator, _other) = waiting_behind_another(&dir);
        coordinator.idle_window = Duration::MAX;
        let (began_ms, began) = coordinator
            .window
            .as_ref()
            .map(|window| (window.began_ms, window.began))
            .unwrap();
        std::thread::sleep(Duration::from_millis(5));
        let idle_admitted_ms = if after { wall_clock_ms() } else { began_ms - 1 };
        raw(&dir)
            .execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)",
                rusqlite::params![
                    crate::machine::ledger::IDLE_ADMITTED_MS,
                    idle_admitted_ms as i64
                ],
            )
            .unwrap();

        assert_eq!(coordinator.poll(), starts(&[]));

        let window = coordinator.window.as_ref().unwrap();
        if after {
            assert!(window.began > began, "the window did not begin again");
            assert!(window.began_ms >= idle_admitted_ms);
        } else {
            assert_eq!(window.began, began, "the window began again");
        }
    }
}
