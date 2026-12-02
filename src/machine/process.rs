//! The coordinator of one bake process: which of its recipes may start, and with how many
//! cores.
//!
//! The level loop reports every event of a level to the [`Coordinator`]: each cache answer,
//! each failed restore and each command that ends. Each report runs one transaction against
//! the ledger and returns the recipes to start with their CPU grants. The ledger here is in
//! memory and holds this process alone, without a machine limit, so the process's capacity is
//! all that bounds its grants.
//
// Lifecycle of a recipe of the current level:
//
// | state \ event          | own cache answer | level's last cache answer | restore success | restore failure | sibling starts         | sibling ends     | command exits    | cancel      |
// |------------------------|------------------|---------------------------|-----------------|-----------------|------------------------|------------------|------------------|-------------|
// | awaiting cache answer  | (1)              | (2)                       | -               | -               | stays                  | stays            | -                | gone        |
// | restoring              | -                | stays (3)                 | done (cached)   | late miss (4)   | stays                  | stays            | -                | gone        |
// | ready, not sized       | -                | enters the queue (5)      | -               | -               | stays                  | stays            | -                | gone        |
// | ready, no capacity     | -                | stays                     | -               | -               | stays                  | enters the queue if its floor fits (6) | - | gone      |
// | waiting                | -                | -                         | -               | -               | ready, no capacity (7) | admitted if its floor fits | -      | gone        |
// | running                | -                | -                         | -               | -               | grant unchanged        | grant unchanged  | grant released (8) | stopped (9) |
// | done                   | -                | -                         | -               | -               | -                      | -                | -                | -           |
// | failed                 | -                | -                         | -               | -               | -                      | -                | -                | -           |
//
// "Enters the queue": the recipe is written to the ledger's waiters with a new sequence, and
// admission runs in the same transaction, so it is running, or waiting when a recipe
// admitted before it in that pass took the capacity its floor needs (7).
// (1) A hit is restored. A miss whose floor equals its ceiling enters the queue at once. A
//     ranged miss is ready, not sized, until the level's last answer, and enters the queue
//     at once when its own answer is that last one. A recipe with caching off is a miss
//     answered when the level starts; a failed lookup is a miss.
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
//     on, a non-zero exit cancels the run at once.
// (9) Its process group gets SIGTERM, then SIGKILL after the grace period. Waiting and ready
//     recipes are withdrawn and no command starts any more.

use std::collections::BTreeMap;

use super::admission::{Grant, Ledger, Process, Waiter, admit};

/// A recipe's CPU request, sized to its process's capacity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub recipe: String,
    pub floor: u32,
    pub ceiling: u32,
}

impl Request {
    /// Whether the request has a single size, so it needs no other recipe's cache answer
    /// before it is granted.
    pub fn is_fixed(&self) -> bool {
        self.floor == self.ceiling
    }
}

/// A recipe admitted to run with a CPU grant of `cores`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub recipe: String,
    pub cores: u32,
}

/// Decides when the recipes of one bake process start and with how many cores.
#[derive(Debug)]
pub struct Coordinator {
    /// This process's id in the ledger.
    id: u64,
    ledger: Ledger,
    /// The most cores this process may grant at once.
    capacity: u32,
    /// Recipes of the current level whose cache answer has not arrived.
    unanswered: usize,
    /// Ranged misses waiting for the level's last cache answer before they can be sized.
    unsized_misses: Vec<Request>,
    /// Ready recipes not in the ledger, because their floor did not fit the capacity left,
    /// keyed by the order in which they became ready.
    ready: BTreeMap<u64, Request>,
    /// This process's waiters in the ledger, by sequence, each with the order in which it
    /// became ready.
    waiting: BTreeMap<u64, (u64, Request)>,
    /// The CPU grant of each running command of this process.
    grants: BTreeMap<String, u32>,
    next_sequence: u64,
    /// The order the next recipe to become ready gets.
    next_ready: u64,
}

impl Coordinator {
    pub fn new(capacity: u32) -> Self {
        let mut coordinator = Coordinator {
            id: u64::from(std::process::id()),
            ledger: Ledger::default(),
            capacity,
            unanswered: 0,
            unsized_misses: Vec::new(),
            ready: BTreeMap::new(),
            waiting: BTreeMap::new(),
            grants: BTreeMap::new(),
            next_sequence: 0,
            next_ready: 0,
        };
        coordinator.write_capacity_left();
        coordinator
    }

    /// Starts a level in which `awaiting` recipes look up the cache and `misses`, the
    /// recipes with caching off, are misses from the start.
    pub fn start_level(&mut self, awaiting: usize, misses: Vec<Request>) -> Vec<Start> {
        self.unanswered = awaiting;
        let eligible = self.eligible(misses);
        self.transact(None, eligible)
    }

    /// Takes one cache answer of the current level: `Some` for a miss, `None` for a hit,
    /// which is restored without holding capacity.
    pub fn answered(&mut self, miss: Option<Request>) -> Vec<Start> {
        self.unanswered -= 1;
        let eligible = self.eligible(miss.into_iter().collect());
        self.transact(None, eligible)
    }

    /// Takes a hit whose restore failed, a miss as of now.
    pub fn restore_failed(&mut self, late_miss: Request) -> Vec<Start> {
        let eligible = self.eligible(vec![late_miss]);
        self.transact(None, eligible)
    }

    /// Takes the end of `recipe`'s command: it exited, or it never started. Its grant is
    /// released once; a recipe without a grant changes nothing.
    pub fn ended(&mut self, recipe: &str) -> Vec<Start> {
        self.transact(Some(recipe), Vec::new())
    }

    /// Withdraws every recipe that is not running, so none is admitted any more.
    pub fn cancel(&mut self) {
        for sequence in std::mem::take(&mut self.waiting).into_keys() {
            self.ledger.remove_waiter(sequence);
        }
        self.ready.clear();
        self.unsized_misses.clear();
        self.unanswered = 0;
    }

    /// Whether no recipe of this process awaits an answer, waits to start or runs.
    pub fn is_idle(&self) -> bool {
        self.unanswered == 0
            && self.unsized_misses.is_empty()
            && self.ready.is_empty()
            && self.waiting.is_empty()
            && self.grants.is_empty()
    }

    /// Returns the misses that may be sized now: each fixed one, and every ranged one held
    /// so far once the level has no answer outstanding. The other ranged misses are held.
    fn eligible(&mut self, misses: Vec<Request>) -> Vec<Request> {
        let (mut eligible, ranged): (Vec<_>, Vec<_>) =
            misses.into_iter().partition(Request::is_fixed);
        self.unsized_misses.extend(ranged);
        if self.unanswered == 0 {
            eligible.append(&mut self.unsized_misses);
        }
        eligible
    }

    /// One transaction against the ledger, returning the recipes admitted to start.
    fn transact(&mut self, ended: Option<&str>, newly_ready: Vec<Request>) -> Vec<Start> {
        // 1. The dead-process sweep has nothing to do: no other process is in this ledger.

        // 2. The grant of the command that ended is deleted, restoring its capacity.
        if let Some(recipe) = ended
            && self.grants.remove(recipe).is_some()
        {
            self.ledger.remove_grant(self.id, recipe);
            self.write_capacity_left();
        }

        // 3. Waiters whose floor no longer fits the capacity left return to the ready list.
        self.withdraw_unfit_waiters();

        // 4. Ready recipes whose floor fits the capacity left enter the queue in the order in
        //    which they became ready, all in this one transaction.
        for request in newly_ready {
            self.ready.insert(self.next_ready, request);
            self.next_ready += 1;
        }
        let capacity_left = self.capacity_left();
        let entering: Vec<u64> = self
            .ready
            .iter()
            .filter(|(_, request)| request.floor <= capacity_left)
            .map(|(&ready_order, _)| ready_order)
            .collect();
        for ready_order in entering {
            if let Some(request) = self.ready.remove(&ready_order) {
                self.enqueue(ready_order, request);
            }
        }

        // 5. Admission. Only this process's admissions are acted on. A waiter passed over
        //    because a recipe admitted before it took the capacity its floor needs returns to
        //    the ready list, so it waits behind the recipes that became ready before it.
        let starts: Vec<Start> = admit(&self.ledger)
            .into_iter()
            .filter(|admission| admission.process == self.id)
            .filter_map(|admission| {
                let (_, request) = self.waiting.remove(&admission.sequence)?;
                self.ledger.remove_waiter(admission.sequence);
                self.ledger.add_grant(Grant {
                    process: self.id,
                    recipe: request.recipe.clone(),
                    cores: admission.cores,
                });
                self.grants.insert(request.recipe.clone(), admission.cores);
                Some(Start {
                    recipe: request.recipe,
                    cores: admission.cores,
                })
            })
            .collect();
        self.write_capacity_left();
        self.withdraw_unfit_waiters();
        starts
    }

    /// Writes a ready recipe to the ledger's waiters with a new sequence.
    fn enqueue(&mut self, ready_order: u64, request: Request) {
        let sequence = self.next_sequence;
        self.next_sequence += 1;
        self.ledger.add_waiter(Waiter {
            sequence,
            process: self.id,
            recipe: request.recipe.clone(),
            floor: request.floor,
            ceiling: request.ceiling,
        });
        self.waiting.insert(sequence, (ready_order, request));
    }

    /// Moves every waiter whose floor does not fit the capacity left back to the ready list,
    /// at its place by the order in which it became ready.
    fn withdraw_unfit_waiters(&mut self) {
        let capacity_left = self.capacity_left();
        let unfit: Vec<u64> = self
            .waiting
            .iter()
            .filter(|(_, (_, request))| request.floor > capacity_left)
            .map(|(&sequence, _)| sequence)
            .collect();
        for sequence in unfit {
            self.ledger.remove_waiter(sequence);
            if let Some((ready_order, request)) = self.waiting.remove(&sequence) {
                self.ready.insert(ready_order, request);
            }
        }
    }

    /// The cores this process may still grant.
    fn capacity_left(&self) -> u32 {
        self.capacity - self.grants.values().sum::<u32>()
    }

    /// Writes this process's row, with its capacity left, to the ledger.
    fn write_capacity_left(&mut self) {
        self.ledger.add_process(Process {
            id: self.id,
            machine_limit: None,
            capacity_left: self.capacity_left(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    fn request(recipe: &str, floor: u32, ceiling: u32) -> Request {
        Request {
            recipe: recipe.to_owned(),
            floor,
            ceiling,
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
            .ready
            .values()
            .map(|request| request.recipe.as_str())
            .collect()
    }

    fn waiting(coordinator: &Coordinator) -> Vec<&str> {
        coordinator
            .waiting
            .values()
            .map(|(_, request)| request.recipe.as_str())
            .collect()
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
        assert_eq!(coordinator.grants, BTreeMap::from([("test".to_owned(), 9)]));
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
    fn cancel_withdraws_waiters() {
        let mut coordinator = Coordinator::new(2);
        coordinator.start_level(0, vec![request("a", 2, 2)]);
        // A transaction withdraws every waiter it does not admit, so the queue holds one only
        // between steps 4 and 5; "b" is written to it here as step 4 would.
        coordinator.enqueue(0, request("b", 1, 1));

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
            let total: u32 = coordinator.grants.values().sum();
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
}
