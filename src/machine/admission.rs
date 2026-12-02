//! Admission of waiting recipes into machine slots.
//!
//! The ledger lists every participating bake process, the CPU grant of every
//! running recipe command, and every recipe waiting for machine slots. [`admit`]
//! reads it and returns the CPU grant each waiter can receive now, across all
//! processes. It writes nothing: each process acts only on its own waiters.

use std::collections::BTreeMap;

/// A bake process taking part in admission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Process {
    pub id: u64,
    /// The machine limit the process read at start. `None` for a process
    /// running without the limit, whose capacity alone bounds its grants.
    pub machine_limit: Option<u32>,
    /// The most the total of CPU grants may reach through an idle admission of
    /// this process's waiter: see [`idle_bound`].
    pub idle_bound: u32,
    /// Cores the process may still grant under its effective `maxParallel`.
    pub capacity_left: u32,
}

/// The machine limit multiplied by the overcommit factor, rounded down.
pub fn idle_bound(machine_limit: u32, overcommit_factor: f64) -> u32 {
    // The cast rounds toward zero and saturates at `u32::MAX`.
    (f64::from(machine_limit) * overcommit_factor) as u32
}

/// The CPU grant of one running recipe command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Grant {
    pub process: u64,
    pub recipe: String,
    pub cores: u32,
}

/// A recipe waiting for machine slots, with the floor and ceiling of its CPU
/// request. A lower sequence means the recipe has waited longer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Waiter {
    pub sequence: u64,
    pub process: u64,
    pub recipe: String,
    pub floor: u32,
    pub ceiling: u32,
}

/// A CPU grant the waiter with `sequence` can receive now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Admission {
    pub sequence: u64,
    pub process: u64,
    pub cores: u32,
    /// Whether the grant comes from idle admission, beyond the machine limit.
    pub by_idle: bool,
}

/// An in-memory ledger of processes, grants and waiters.
#[derive(Debug, Clone, Default)]
pub struct Ledger {
    processes: BTreeMap<u64, Process>,
    grants: Vec<Grant>,
    /// Kept ordered by sequence, oldest first.
    waiters: Vec<Waiter>,
}

impl Ledger {
    /// Adds a process, replacing any process with the same id.
    pub fn add_process(&mut self, process: Process) {
        self.processes.insert(process.id, process);
    }

    /// Removes a process together with its grants and waiters.
    pub fn remove_process(&mut self, id: u64) {
        self.processes.remove(&id);
        self.grants.retain(|grant| grant.process != id);
        self.waiters.retain(|waiter| waiter.process != id);
    }

    pub fn add_grant(&mut self, grant: Grant) {
        self.grants.push(grant);
    }

    /// Removes the grant of `recipe` in `process`.
    pub fn remove_grant(&mut self, process: u64, recipe: &str) {
        self.grants
            .retain(|grant| grant.process != process || grant.recipe != recipe);
    }

    /// Adds a waiter at its place in sequence order.
    pub fn add_waiter(&mut self, waiter: Waiter) {
        let index = self
            .waiters
            .partition_point(|queued| queued.sequence <= waiter.sequence);
        self.waiters.insert(index, waiter);
    }

    pub fn remove_waiter(&mut self, sequence: u64) {
        self.waiters.retain(|waiter| waiter.sequence != sequence);
    }
}

/// Returns the CPU grant every waiter in `ledger` can receive now, oldest
/// waiter first.
///
/// Waiters are walked oldest first. A waiter's binding limit is the lowest
/// machine limit among its own process and the processes of the waiters
/// already admitted in this pass, and its free slots are that limit minus the
/// total of CPU grants and the grants admitted in this pass, never below zero.
/// A waiter is admitted at its floor when the floor fits its process's
/// capacity left and its free slots. Capacity is checked first: a waiter whose
/// floor does not fit it is passed over, while one whose floor does not fit
/// the free slots stops the walk for every younger waiter in every process.
///
/// The slots left over then go one at a time to the admitted waiter with the
/// smallest grant, the oldest on ties, never above its ceiling, its process's
/// capacity left, or the lowest machine limit among the processes of all
/// admitted waiters.
///
/// `idle` is the process and the idle cores it measured over its latest idle
/// window. When the walk stops at a waiter before admitting any, and `idle`
/// was measured by that waiter's own process, the waiter is considered for
/// idle admission: it is granted the smallest of its ceiling, its process's
/// capacity left, the idle cores and the room the total of CPU grants leaves
/// under its process's idle bound, provided that is at least its floor.
pub fn admit(ledger: &Ledger, idle: Option<(u64, u32)>) -> Vec<Admission> {
    let total: u32 = ledger.grants.iter().map(|grant| grant.cores).sum();
    let mut capacity: BTreeMap<u64, u32> = ledger
        .processes
        .values()
        .map(|process| (process.id, process.capacity_left))
        .collect();

    // Admitted waiters with their ceilings, oldest first.
    let mut admitted: Vec<(Admission, u32)> = Vec::new();
    let mut admitted_cores = 0;
    // The lowest machine limit among the processes of admitted waiters.
    let mut binding: Option<u32> = None;

    for waiter in &ledger.waiters {
        let (Some(process), Some(capacity_left)) = (
            ledger.processes.get(&waiter.process),
            capacity.get_mut(&waiter.process),
        ) else {
            continue;
        };
        if waiter.floor > *capacity_left {
            continue;
        }
        let limit = lowest(binding, process.machine_limit);
        if let Some(limit) = limit
            && waiter.floor > limit.saturating_sub(total + admitted_cores)
        {
            if admitted.is_empty() {
                // Nothing admitted in this pass leaves no slot over to give out.
                return idle_admission(process, waiter, total, idle)
                    .into_iter()
                    .collect();
            }
            break;
        }
        *capacity_left -= waiter.floor;
        admitted_cores += waiter.floor;
        binding = limit;
        admitted.push((
            Admission {
                sequence: waiter.sequence,
                process: waiter.process,
                cores: waiter.floor,
                by_idle: false,
            },
            waiter.ceiling,
        ));
    }

    // `None` when no admitted waiter's process runs under a machine limit.
    let mut leftover = binding.map(|limit| limit.saturating_sub(total + admitted_cores));
    while leftover != Some(0) {
        let Some((next, _)) = admitted
            .iter_mut()
            .filter(|(admission, ceiling)| {
                admission.cores < *ceiling && capacity[&admission.process] > 0
            })
            .min_by_key(|(admission, _)| admission.cores)
        else {
            break;
        };
        next.cores += 1;
        if let Some(capacity_left) = capacity.get_mut(&next.process) {
            *capacity_left -= 1;
        }
        leftover = leftover.map(|slots| slots - 1);
    }

    admitted
        .into_iter()
        .map(|(admission, _)| admission)
        .collect()
}

/// The idle admission of `waiter` of `process`, the oldest waiter left once
/// waiters passed over for capacity are set aside, whose floor does not fit
/// the free slots. `None` unless `idle` was measured by `process` and leaves
/// room for the floor.
fn idle_admission(
    process: &Process,
    waiter: &Waiter,
    total: u32,
    idle: Option<(u64, u32)>,
) -> Option<Admission> {
    let (measured_by, idle_cores) = idle?;
    if measured_by != process.id {
        return None;
    }
    let cores = waiter
        .ceiling
        .min(process.capacity_left)
        .min(idle_cores)
        .min(process.idle_bound.saturating_sub(total));
    (cores >= waiter.floor).then_some(Admission {
        sequence: waiter.sequence,
        process: process.id,
        cores,
        by_idle: true,
    })
}

/// The lower of two optional machine limits, where `None` imposes no limit.
fn lowest(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    a.into_iter().chain(b).min()
}

#[cfg(test)]
mod tests {
    use super::*;
    use test_case::test_case;

    /// Builds a ledger from tuples: processes as (id, machine limit, capacity
    /// left), each with an overcommit factor of 1.0, grants as (process,
    /// cores), waiters as (sequence, process, floor, ceiling).
    fn ledger(
        processes: &[(u64, Option<u32>, u32)],
        grants: &[(u64, u32)],
        waiters: &[(u64, u64, u32, u32)],
    ) -> Ledger {
        let mut ledger = Ledger::default();
        for &(id, machine_limit, capacity_left) in processes {
            ledger.add_process(Process {
                id,
                machine_limit,
                idle_bound: machine_limit.unwrap_or(0),
                capacity_left,
            });
        }
        for (index, &(process, cores)) in grants.iter().enumerate() {
            ledger.add_grant(Grant {
                process,
                recipe: format!("running{index}"),
                cores,
            });
        }
        for &(sequence, process, floor, ceiling) in waiters {
            ledger.add_waiter(Waiter {
                sequence,
                process,
                recipe: format!("waiting{sequence}"),
                floor,
                ceiling,
            });
        }
        ledger
    }

    /// Expected admissions as (sequence, process, cores).
    fn admissions(expected: &[(u64, u64, u32)]) -> Vec<Admission> {
        expected
            .iter()
            .map(|&(sequence, process, cores)| Admission {
                sequence,
                process,
                cores,
                by_idle: false,
            })
            .collect()
    }

    /// Builds a ledger like [`ledger`], with processes as (id, machine limit,
    /// overcommit factor, capacity left).
    fn idle_ledger(
        processes: &[(u64, u32, f64, u32)],
        grants: &[(u64, u32)],
        waiters: &[(u64, u64, u32, u32)],
    ) -> Ledger {
        let mut ledger = ledger(&[], grants, waiters);
        for &(id, machine_limit, overcommit_factor, capacity_left) in processes {
            ledger.add_process(Process {
                id,
                machine_limit: Some(machine_limit),
                idle_bound: idle_bound(machine_limit, overcommit_factor),
                capacity_left,
            });
        }
        ledger
    }

    // Running recipes hold 7 of 9 slots, one of them 2. "test" needs 4, then
    // "lint" needs 1.
    #[test_case(&[(1, Some(9), 9), (2, Some(9), 9)], &[(2, 5), (2, 2)], &[(1, 1, 4, 4), (2, 1, 1, 1)], &[] ; "a later small waiter does not overtake a waiting large one")]
    #[test_case(&[(1, Some(9), 9), (2, Some(9), 9)], &[(2, 5)], &[(1, 1, 4, 4), (2, 1, 1, 1)], &[(1, 1, 4)] ; "the large waiter starts once its floor fits and the small one keeps waiting")]
    // A recipe holding all 9 slots ends; B (3 to 9) has waited longer than C (3 to 9).
    #[test_case(&[(1, Some(9), 9), (2, Some(9), 9)], &[(2, 9)], &[(1, 1, 3, 9), (2, 1, 3, 9)], &[] ; "waiters stay waiting while every slot is held")]
    #[test_case(&[(1, Some(9), 9)], &[], &[(1, 1, 3, 9), (2, 1, 3, 9)], &[(1, 1, 5), (2, 1, 4)] ; "two ranged waiters split freed slots oldest first on ties")]
    // Four waiters of 3 to 9 in separate processes, 9 slots free.
    #[test_case(&[(1, Some(9), 9), (2, Some(9), 9), (3, Some(9), 9), (4, Some(9), 9)], &[], &[(1, 1, 3, 9), (2, 2, 3, 9), (3, 3, 3, 9), (4, 4, 3, 9)], &[(1, 1, 3), (2, 2, 3), (3, 3, 3)] ; "a fourth waiter waits because its floor does not fit")]
    // B (3 to 4) has waited longer than C (3 to 9), 9 slots free.
    #[test_case(&[(1, Some(9), 9)], &[], &[(1, 1, 3, 4), (2, 1, 3, 9)], &[(1, 1, 4), (2, 1, 5)] ; "a ceiling passes its unused share to the other waiter")]
    // B's process has capacity 4, C's has 9; B has waited longer.
    #[test_case(&[(1, Some(9), 4), (2, Some(9), 9)], &[], &[(1, 1, 3, 9), (2, 2, 3, 9)], &[(1, 1, 4), (2, 2, 5)] ; "process capacity caps a grant and passes the unused share on")]
    // B (1 to 9) has waited longer than C (5 to 9), 9 slots free.
    #[test_case(&[(1, Some(9), 9)], &[], &[(1, 1, 1, 9), (2, 1, 5, 9)], &[(1, 1, 4), (2, 1, 5)] ; "a higher floor does not earn a larger share")]
    // Limit 4. A has capacity 0 left and a second recipe waiting; B's "lint"
    // began waiting later, with 3 slots free.
    #[test_case(&[(1, Some(4), 0), (2, Some(4), 9)], &[(1, 1)], &[(1, 1, 1, 1), (2, 2, 1, 1)], &[(2, 2, 1)] ; "a waiter held back by its own process does not hold back another process")]
    // Limit 4, all slots free. B's "build" (3) began waiting at second 6, A's
    // "test" (3 to 4, capacity 3) at second 8; listed out of order.
    #[test_case(&[(1, Some(4), 3), (2, Some(4), 9)], &[], &[(8, 1, 3, 4), (6, 2, 3, 3)], &[(6, 2, 3)] ; "the waiter whose wait began first starts")]
    // Limit 4, 4 slots free. A (capacity 3) has two waiters of 2; B's waiter
    // of 2 is younger than both.
    #[test_case(&[(1, Some(4), 3), (2, Some(4), 9)], &[], &[(1, 1, 2, 2), (2, 1, 2, 2), (3, 2, 2, 2)], &[(1, 1, 2), (3, 2, 2)] ; "admission consumes process capacity as it goes")]
    // A started under limit 4 and holds the grants; B reads limit 2 and has
    // one recipe without a CPU request.
    #[test_case(&[(1, Some(4), 0), (2, Some(2), 9)], &[(1, 1), (1, 1), (1, 1), (1, 1)], &[(1, 2, 1, 1)], &[] ; "a lowered limit holds back a waiter while grants total 4")]
    #[test_case(&[(1, Some(4), 0), (2, Some(2), 9)], &[(1, 1), (1, 1), (1, 1)], &[(1, 2, 1, 1)], &[] ; "a lowered limit holds back a waiter while grants total 3")]
    #[test_case(&[(1, Some(4), 0), (2, Some(2), 9)], &[(1, 1), (1, 1)], &[(1, 2, 1, 1)], &[] ; "a lowered limit holds back a waiter while grants total 2")]
    #[test_case(&[(1, Some(4), 0), (2, Some(2), 9)], &[(1, 1)], &[(1, 2, 1, 1)], &[(1, 2, 1)] ; "a lowered limit admits a waiter once grants total 1")]
    // P1 read limit 2 and has the oldest waiter; P2 read limit 4.
    #[test_case(&[(1, Some(2), 9), (2, Some(4), 9)], &[(3, 1), (3, 1)], &[(1, 1, 1, 1), (2, 2, 1, 1)], &[] ; "an older waiter under a lower limit holds back a younger one")]
    #[test_case(&[(1, Some(2), 9), (2, Some(4), 9)], &[(3, 1)], &[(1, 1, 1, 1), (2, 2, 1, 1)], &[(1, 1, 1)] ; "an older waiter under a lower limit starts alone in strict order")]
    #[test_case(&[(1, Some(2), 9), (2, Some(4), 9)], &[(3, 1), (1, 1)], &[(2, 2, 1, 1)], &[(2, 2, 1)] ; "the younger waiter under a higher limit starts on the next pass")]
    // No machine limit: the process's capacity stands in for free slots.
    #[test_case(&[(1, None, 9)], &[], &[(1, 1, 3, 9)], &[(1, 1, 9)] ; "a lone waiter without a limit gets the whole capacity")]
    #[test_case(&[(1, None, 9)], &[], &[(1, 1, 1, 9), (2, 1, 1, 9), (3, 1, 1, 9)], &[(1, 1, 3), (2, 1, 3), (3, 1, 3)] ; "three waiters without a limit share the capacity")]
    #[test_case(&[(1, None, 5)], &[(1, 4)], &[(1, 1, 1, 9)], &[(1, 1, 5)] ; "a process without a limit sizes against its capacity alone")]
    // Process 1 fills the slots; its waiter's floor of 3 misses the 1 slot
    // left, so the younger waiters of process 2 must keep waiting.
    #[test_case(&[(1, Some(4), 9), (2, Some(4), 9)], &[(1, 3)], &[(1, 1, 3, 3), (2, 2, 1, 1), (3, 1, 1, 1)], &[] ; "a floor that misses the free slots stops every younger waiter in any process")]
    // The oldest waiter's floor of 3 misses both its capacity of 1 and the 2
    // free slots; capacity is checked first, so it is passed over.
    #[test_case(&[(1, Some(4), 1), (2, Some(4), 9)], &[(2, 2)], &[(1, 1, 3, 3), (2, 2, 2, 2)], &[(2, 2, 2)] ; "a floor that misses its process capacity is passed over and younger waiters proceed")]
    // P1 reads limit 4, P2 limit 2; both fit at their floor, and the leftover
    // stays within P2's limit.
    #[test_case(&[(1, Some(4), 9), (2, Some(2), 9)], &[], &[(1, 1, 1, 4), (2, 2, 1, 4)], &[(1, 1, 1), (2, 2, 1)] ; "leftover slots stay within the lowest limit of the admitted waiters")]
    #[test_case(&[(1, Some(2), 9)], &[(1, 5)], &[(1, 1, 1, 1)], &[] ; "free slots stay at zero when the total is above the limit")]
    #[test_case(&[(1, Some(4), 9)], &[], &[(1, 1, 6, 6), (2, 1, 1, 1)], &[] ; "a floor above every limit stops the walk")]
    fn admits(
        processes: &[(u64, Option<u32>, u32)],
        grants: &[(u64, u32)],
        waiters: &[(u64, u64, u32, u32)],
        expected: &[(u64, u64, u32)],
    ) {
        assert_eq!(
            admit(&ledger(processes, grants, waiters), None),
            admissions(expected)
        );
    }

    // Processes as (id, machine limit, overcommit factor, capacity left); `idle` as (process
    // that measured, idle cores); admissions as (sequence, process, cores, by idle).
    //
    // Limit 2, factor 1.5: two running recipes hold both slots, and one without a CPU request waits.
    #[test_case(&[(1, 2, 1.5, 0), (2, 2, 1.5, 9)], &[(1, 1), (1, 1)], &[(1, 2, 1, 1)], Some((2, 1)), &[(1, 2, 1, true)] ; "one idle core admits a one-core waiter to a total of 3")]
    // Limit 9, factor 1.5, so the total may reach 13.
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 3, 9)], Some((2, 7)), &[(1, 2, 4, true)] ; "a waiter starts on cores a running recipe is not using")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 3, 9)], Some((2, 1)), &[] ; "a busy machine admits nobody beyond the limit")]
    #[test_case(&[(1, 9, 1.5, 1), (2, 9, 1.5, 9)], &[(1, 8)], &[(1, 2, 3, 9)], Some((2, 7)), &[(1, 2, 5, true)] ; "a waiter starts by idle admission when fewer slots are free than its floor")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 4, 9)], Some((2, 3)), &[] ; "fewer idle cores than the floor do not admit it")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9), (1, 4)], &[(1, 2, 1, 1)], Some((2, 6)), &[] ; "the bound stops a second idle admission")]
    #[test_case(&[(1, 9, 1.0, 0), (2, 9, 1.0, 9)], &[(1, 9)], &[(1, 2, 1, 1)], Some((2, 8)), &[] ; "a factor of 1.0 turns idle admission off")]
    // B (1 to 1) has waited longer than C (1 to 1), in different processes.
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9), (3, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 1, 1), (2, 3, 1, 1)], Some((2, 7)), &[(1, 2, 1, true)] ; "only the older of two waiters starts on one measurement")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 8), (3, 9, 1.5, 9)], &[(1, 9), (2, 1)], &[(2, 3, 1, 1)], None, &[] ; "the younger waiter waits without a new measurement")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 8), (3, 9, 1.5, 9)], &[(1, 9), (2, 1)], &[(2, 3, 1, 1)], Some((3, 1)), &[(2, 3, 1, true)] ; "the younger waiter starts on a new measurement")]
    // Each term of the grant binds in turn, all slots of limit 9 held.
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 1, 2)], Some((2, 7)), &[(1, 2, 2, true)] ; "the ceiling bounds the grant")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 3)], &[(1, 9)], &[(1, 2, 1, 9)], Some((2, 7)), &[(1, 2, 3, true)] ; "the process capacity bounds the grant")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 2, 1, 9)], Some((2, 2)), &[(1, 2, 2, true)] ; "the idle cores bound the grant")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9), (1, 2)], &[(1, 2, 1, 9)], Some((2, 7)), &[(1, 2, 2, true)] ; "the room under the bound bounds the grant")]
    #[test_case(&[(1, 9, 1.5, 0), (2, 9, 1.5, 9)], &[(1, 9), (1, 6)], &[(1, 2, 1, 9)], Some((2, 7)), &[] ; "a total above the bound leaves no room")]
    #[test_case(&[(1, 4, 2.0, 0), (2, 4, 2.0, 9)], &[(1, 4)], &[(1, 2, 1, 9)], Some((2, 7)), &[(1, 2, 4, true)] ; "a factor of 2 doubles the limit")]
    // Only the oldest waiter, and only when nothing was admitted before it.
    #[test_case(&[(1, 9, 1.5, 9), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 1, 3, 9), (2, 2, 1, 1)], Some((2, 7)), &[] ; "a younger waiter is never admitted by idle")]
    #[test_case(&[(1, 9, 1.5, 9)], &[(1, 7)], &[(1, 1, 1, 1), (2, 1, 3, 3)], Some((1, 7)), &[(1, 1, 1, false)] ; "no idle admission after a waiter is admitted in the same pass")]
    #[test_case(&[(1, 9, 1.5, 9)], &[(1, 5)], &[(1, 1, 1, 9)], Some((1, 7)), &[(1, 1, 4, false)] ; "a waiter that fits the free slots is admitted within the limit")]
    #[test_case(&[(1, 9, 1.5, 2), (2, 9, 1.5, 9)], &[(1, 9)], &[(1, 1, 5, 9), (2, 2, 1, 1)], Some((2, 7)), &[(2, 2, 1, true)] ; "a waiter passed over for capacity does not stop idle admission of the next")]
    // Only the waiter's own process, with its own measurement.
    #[test_case(&[(1, 9, 1.5, 9), (2, 9, 1.5, 9)], &[(2, 9)], &[(1, 1, 1, 1)], Some((2, 7)), &[] ; "another process's measurement admits nobody")]
    #[test_case(&[(1, 9, 1.5, 9), (2, 9, 1.5, 9)], &[(2, 9)], &[(1, 1, 1, 1)], None, &[] ; "no measurement admits nobody")]
    // Mixed limits: P1 under limit 2 (bound 3), P2 under limit 8 (bound 12).
    #[test_case(&[(1, 2, 1.5, 9), (2, 8, 1.5, 9)], &[(2, 8)], &[(1, 2, 1, 4)], Some((2, 6)), &[(1, 2, 4, true)] ; "a higher limit lifts the total above a lower bound")]
    #[test_case(&[(1, 2, 1.5, 9), (2, 8, 1.5, 9)], &[(2, 8)], &[(1, 1, 1, 4)], Some((1, 6)), &[] ; "a lower limit keeps its waiter within its own bound")]
    #[test_case(&[(1, 2, 1.5, 9), (2, 8, 1.5, 9)], &[(2, 2)], &[(1, 1, 1, 4)], Some((1, 6)), &[(1, 1, 1, true)] ; "a lower limit admits up to its own bound")]
    // Mixed factors under limit 4: P1 at 2.0 (bound 8), P2 at 1.0 (bound 4).
    #[test_case(&[(1, 4, 2.0, 9), (2, 4, 1.0, 9)], &[(1, 4)], &[(1, 2, 1, 9)], Some((2, 7)), &[] ; "a factor of 1.0 keeps its waiter at the limit beside a higher factor")]
    fn admits_by_idle(
        processes: &[(u64, u32, f64, u32)],
        grants: &[(u64, u32)],
        waiters: &[(u64, u64, u32, u32)],
        idle: Option<(u64, u32)>,
        expected: &[(u64, u64, u32, bool)],
    ) {
        let expected: Vec<Admission> = expected
            .iter()
            .map(|&(sequence, process, cores, by_idle)| Admission {
                sequence,
                process,
                cores,
                by_idle,
            })
            .collect();
        assert_eq!(
            admit(&idle_ledger(processes, grants, waiters), idle),
            expected
        );
    }

    #[test]
    fn an_idle_admission_never_lifts_the_total_above_its_process_bound() {
        for (limit, factor) in [(1, 1.0), (1, 2.0), (2, 1.5), (4, 1.25), (9, 1.5), (8, 3.0)] {
            let (bound, most) = (idle_bound(limit, factor), limit * 3 + 2);
            for total in 0..=most {
                for (floor, ceiling) in [(1, 1), (1, 4), (2, 3), (3, 9)] {
                    for capacity in [floor, floor + 2, 99] {
                        for idle in 0..=most {
                            // Another process, under limit 1, holds the grants.
                            let ledger = idle_ledger(
                                &[(1, 1, 1.0, 0), (2, limit, factor, capacity)],
                                &[(1, total)],
                                &[(1, 2, floor, ceiling)],
                            );
                            for Admission { cores, by_idle, .. } in admit(&ledger, Some((2, idle)))
                            {
                                let most_cores = ceiling.min(capacity);
                                if by_idle {
                                    assert!(
                                        total + cores <= bound,
                                        "{total} + {cores} above {bound}"
                                    );
                                    assert!(floor <= cores && cores <= most_cores.min(idle));
                                } else {
                                    assert!(
                                        total + cores <= limit,
                                        "{total} + {cores} above {limit}"
                                    );
                                    assert!(floor <= cores && cores <= most_cores);
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn removing_rows_changes_what_is_admitted() {
        // Process 2's running recipe holds every slot of limit 2.
        let mut ledger = ledger(
            &[(1, Some(2), 9), (2, Some(2), 9), (3, Some(2), 9)],
            &[(2, 2)],
            &[(1, 3, 2, 2), (2, 1, 1, 1)],
        );
        assert_eq!(admit(&ledger, None), admissions(&[]));

        ledger.remove_grant(2, "running0");
        assert_eq!(admit(&ledger, None), admissions(&[(1, 3, 2)]));

        ledger.remove_waiter(1);
        assert_eq!(admit(&ledger, None), admissions(&[(2, 1, 1)]));

        ledger.add_waiter(Waiter {
            sequence: 3,
            process: 3,
            recipe: "again".into(),
            floor: 2,
            ceiling: 2,
        });
        ledger.remove_process(1);
        assert_eq!(admit(&ledger, None), admissions(&[(3, 3, 2)]));
    }
}
