# Bake

Bake is a parallel task runner that caches recipe results by hashing their inputs. These are the terms its specs and docs rely on.

## Caching

**Local cache**:
The on-disk cache bake reads and writes on this machine, holding stored blobs and the results recorded for each cache key.
_Avoid_: CAS cache, disk cache

**Cache key**:
The hash identifying one recipe result, derived from the recipe's inputs, command, variables and dependencies.
_Avoid_: Action key, recipe hash

## Git worktrees

**Main worktree**:
The working tree that holds a repository's `.git` directory.
_Avoid_: Primary checkout, root repo

**Linked worktree**:
An additional working tree of the same repository, created with `git worktree add`, often one per coding agent.
_Avoid_: Secondary checkout, agent worktree

## Scheduling

**Execution level**:
A set of recipes whose dependencies all lie in earlier levels. Bake makes a level's recipes eligible to run together and starts the next level only when every recipe of the current one has finished.
_Avoid_: Stage, wave, batch

**Machine limit**:
The most CPU cores that may be granted at once to recipe commands across every bake process of one OS user on one machine, other than by idle admission.
_Avoid_: Global maxParallel, machine-wide pool

**Machine slot**:
One core of the machine limit, held by a running recipe command from its start until it ends, its bake process dies, or its bake process stops using the machine limit. The number of free machine slots is the machine limit minus the total of CPU grants, or zero when that total is at or above the machine limit.
_Avoid_: Token, permit

**CPU request**:
The range of cores a recipe declares it can use: a floor it will not start below and a ceiling it cannot use more than. A recipe that declares none has a floor and ceiling of 1. A floor above the machine limit or above its bake process's capacity is lowered to fit.
_Avoid_: CPU budget, weight, limit

**CPU grant**:
The number of cores a recipe command is given, decided when the command starts, fixed until it ends, and passed to the command as `BAKE_CPUS`. A CPU grant counts toward the total of CPU grants whether it was made within the machine limit or beyond it by idle admission. Two kinds of bake process make CPU grants that do not count: one running without the machine limit, because it was turned off or because the process could not reach the shared state, and one started with `BAKE_CPUS` already set, as happens when a recipe command runs bake, whose CPU grants come out of that value.
_Avoid_: Allocation, width

**Idle cores**:
The machine's CPU capacity that no process is using, bake or otherwise, measured over a period of time.
_Avoid_: Free cores (those are machine slots nobody holds)

**Idle admission**:
Starting a waiting recipe beyond the machine limit because the machine has idle cores.
_Avoid_: Reclaiming, bursting

**Overcommit factor**:
The multiple of the machine limit that the total of CPU grants may reach through idle admission; 1.0 turns idle admission off.
_Avoid_: Burst ratio, cap
