//! The machine ledger: the processes, CPU grants and waiters that admission reads, with the
//! time of the latest idle admission, and the one transaction through which a bake process
//! changes them.
//!
//! [`Handle::open`] joins the ledger shared by the bake processes of one OS user, a SQLite
//! database in a directory they all use. Each process holds an exclusive `flock` on a lock
//! file of its own for as long as it takes part, and every transaction first sweeps out the
//! rows of each other process whose lock is free or whose lock file is gone.
//! [`Handle::in_memory`] is the ledger of a process that takes part alone, without a machine
//! limit. Both offer the same [`Handle::transact`], so a caller is written once for either.
//
// A participant's states and what each event does to it. "Own transaction" is a call to
// `Handle::transact`; "another's sweep" is the start of another process's transaction, which
// probes this participant's lock file. "Lock file missing" is the lock file removed by anything
// but bake, "probe error" another process's probe of it failing other than with NotFound, and
// "database busy" and "database error" the outcome of this participant's own call.
//
// | state \ event                     | own transaction | another's sweep | lock file missing | probe error | database busy | database error | drop |
// |-----------------------------------|-----------------|-----------------|-------------------|-------------|---------------|----------------|------|
// | lock held, row absent             | - (1)           | not probed (2)  | row inserted, then as registered | not probed (2) | `open` returns Busy (3) | `open` returns Failed (3) | - (1) |
// | registered                        | committed (4)   | lock busy: rows kept | the next sweep deletes its rows and retires its id: rows swept | rows kept | Busy, rolled back (5) | Failed, rolled back (5) | left (6) |
// | registered with waiters           | committed (4); its waiters hold back younger ones in every process; its oldest waiter may start by idle admission (9) | lock busy: rows kept | waiters deleted with its rows: rows swept | rows kept | Busy, rolled back (5) | Failed, rolled back (5) | left (6) |
// | registered with grants            | committed (4); its grants count in every process's admission | lock busy: rows kept | grants deleted with its rows: rows swept | rows kept | Busy, rolled back (5) | Failed, rolled back (5) | left (6) |
// | lock released with rows present   | - (7)           | lock taken: rows deleted and id retired, lock file unlinked after commit: rows swept | rows deleted and id retired, unlink finds nothing: rows swept | rows kept until a probe takes the lock or finds the file missing | - (7) | - (7) | - (7) |
// | rows swept                        | Failed: its row is gone, nothing written (8) | no row, nothing probed | nothing | nothing probed | Busy (8) | Failed (8) | nothing deleted, lock file unlinked if present, lock released |
//
// (1) `open` takes the lock, then inserts the row before it returns a handle, so no handle
//     exists yet to call or drop.
// (2) A sweep probes only the lock files its rows name. Taking the lock before inserting the
//     row means no row ever names a lock file whose owner has not locked it.
// (3) The lock file is unlinked and the lock released; nothing is written. An id another
//     process holds or that is retired is refused without an error: `open` removes the lock
//     file it created and retries with a new random id. A new id whose lock file already
//     exists is retried too, leaving that file alone.
// (4) The check that the database file at its path is still the one opened, since a connection
//     keeps working on a file that was deleted or replaced (Failed otherwise), then
//     `BEGIN IMMEDIATE`, the check that its own row still exists, the sweep, the caller's
//     operations, commit, and the unlink of each lock file the sweep found dead.
// (5) The whole transaction is rolled back, the sweep with it, and no lock file is unlinked.
//     Busy means the busy timeout expired; Failed means the shared state can no longer be used.
// (6) `leave` or drop checks the database file as a transaction does, deletes its processes,
//     grants and waiters rows and retires its id, then unlinks the lock file and releases the
//     lock; a database file that is not the one opened deletes nothing. Rows left behind by a
//     failed delete are swept as a missing lock file.
// (7) The process is gone, so it makes no calls. A killed process is in this state.
// (8) A live owner whose rows another process swept, because its lock file went missing. A
//     dead owner makes no calls. The order is `BEGIN IMMEDIATE` (Busy), then the own-row check.
//     Its id is retired in the transaction that deletes its rows, so no later process registers
//     it: the own-row check never finds another process's row, and an unlink of its lock file
//     after that commit can only remove the file of a registration that is refused.
// (9) Only when it is the oldest waiter left once those passed over for capacity are set
//     aside, its floor does not fit the free slots, and the process passes admission an idle
//     measurement of its own whose window began after the time in `meta`. The idle admission
//     writes the current time to `meta` in the same transaction as the caller's grant, so a
//     rolled back transaction keeps the earlier time, and the `meta` row is never deleted.

use std::ffi::OsString;
use std::fs::{self, File, TryLockError};
use std::io::{self, ErrorKind};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, anyhow};
use log::debug;
use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use super::admission::{Admission, Grant, Ledger, Process, Waiter, admit, idle_bound};
use super::idle::Measurement;

/// How long a ledger call waits for another process's transaction before it returns
/// [`LedgerError::Busy`].
const BUSY_TIMEOUT: Duration = Duration::from_millis(250);

/// The id of the only process in an in-memory ledger.
const IN_MEMORY_ID: u64 = 0;

/// Ids are random `u64`s stored as SQLite integers. An id whose rows were deleted is retired
/// and never registered again, so nothing its former owner or a pending removal of its lock
/// file does can reach a later process. Waiter sequences are never reused, so the queue order
/// of a waiter queued again is behind every waiter queued before it.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS processes (
        id INTEGER PRIMARY KEY,
        lock_path BLOB NOT NULL,
        machine_limit INTEGER NOT NULL,
        overcommit_factor REAL NOT NULL,
        capacity_left INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS grants (
        process_id INTEGER NOT NULL,
        recipe TEXT NOT NULL,
        cores INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS waiters (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        process_id INTEGER NOT NULL,
        recipe TEXT NOT NULL,
        floor INTEGER NOT NULL,
        ceiling INTEGER NOT NULL
    );
    CREATE TABLE IF NOT EXISTS retired (
        id INTEGER PRIMARY KEY
    );
    CREATE TABLE IF NOT EXISTS meta (
        key TEXT PRIMARY KEY,
        value INTEGER NOT NULL
    );
";

/// The `meta` key of the wall-clock time, in milliseconds since the Unix epoch, of the latest
/// idle admission by any process.
pub(super) const IDLE_ADMITTED_MS: &str = "idle_admitted_ms";

/// Why a ledger call did not complete.
#[derive(Debug)]
pub enum LedgerError {
    /// Another process held the database for longer than the busy timeout. Nothing changed,
    /// and the call can be made again.
    Busy,
    /// The shared state can no longer be used.
    Failed(anyhow::Error),
}

impl std::fmt::Display for LedgerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            LedgerError::Busy => write!(f, "the machine ledger is busy"),
            LedgerError::Failed(error) => write!(f, "the machine ledger cannot be used: {error:#}"),
        }
    }
}

impl std::error::Error for LedgerError {}

impl From<rusqlite::Error> for LedgerError {
    fn from(error: rusqlite::Error) -> Self {
        if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
            LedgerError::Busy
        } else {
            LedgerError::Failed(error.into())
        }
    }
}

/// One bake process's handle on the machine ledger. It is synchronous: a caller hosts it on a
/// thread of its own.
#[derive(Debug)]
pub struct Handle {
    inner: Inner,
}

#[derive(Debug)]
enum Inner {
    InMemory { ledger: Ledger, next_sequence: u64 },
    Shared(Shared),
}

/// A process's place in the shared ledger.
#[derive(Debug)]
struct Shared {
    id: u64,
    conn: Connection,
    db_path: PathBuf,
    /// The device and inode of the database file `conn` opened.
    db_file: (u64, u64),
    lock_path: PathBuf,
    /// The exclusive lock held while this process takes part; `None` once it has left.
    lock: Option<File>,
}

impl Handle {
    /// A ledger holding this process alone, without a machine limit, so `capacity_left` is all
    /// that bounds its CPU grants. Its operations never return an error.
    pub fn in_memory(capacity_left: u32) -> Handle {
        let mut ledger = Ledger::default();
        ledger.add_process(Process {
            id: IN_MEMORY_ID,
            machine_limit: None,
            idle_bound: 0,
            capacity_left,
        });
        Handle {
            inner: Inner::InMemory {
                ledger,
                next_sequence: 0,
            },
        }
    }

    /// Joins the ledger shared through `dir`: the database `dir/machine.db` and a lock file
    /// under `dir/machine/`, each created as needed. The process takes the lock on its own
    /// lock file, then registers with the machine limit and overcommit factor it read at
    /// start, which stay as stored for as long as it takes part.
    pub fn open(
        dir: &Path,
        machine_limit: u32,
        overcommit_factor: f64,
        capacity_left: u32,
    ) -> Result<Handle, LedgerError> {
        fs::create_dir_all(dir)
            .with_context(|| format!("cannot create {}", dir.display()))
            .map_err(LedgerError::Failed)?;
        let db_path = dir.join("machine.db");
        let mut conn = connect(&db_path)?;
        let db_file = file_identity(&db_path).map_err(LedgerError::Failed)?;
        let lock_dir = dir.join("machine");
        loop {
            let (id, lock_path, lock) = take_lock(&lock_dir).map_err(LedgerError::Failed)?;
            let registered = register(
                &mut conn,
                id,
                &lock_path,
                machine_limit,
                overcommit_factor,
                capacity_left,
            );
            if matches!(registered, Ok(true)) {
                return Ok(Handle {
                    inner: Inner::Shared(Shared {
                        id,
                        conn,
                        db_path,
                        db_file,
                        lock_path,
                        lock: Some(lock),
                    }),
                });
            }
            remove_lock_file(&lock_path);
            drop(lock);
            // An id in use or retired is refused: try another.
            registered?;
        }
    }

    /// Runs `operations` as one atomic transaction on this process's rows and returns what
    /// they return. An error from `operations` keeps none of their changes. In the shared
    /// ledger the transaction starts with `BEGIN IMMEDIATE` and the sweep of every process
    /// that no longer takes part, and an error rolls the sweep back too. `operations` must not
    /// wait on anything: other processes wait for it.
    pub fn transact<T>(
        &mut self,
        operations: impl FnOnce(&mut Transaction<'_>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        match &mut self.inner {
            Inner::InMemory {
                ledger,
                next_sequence,
            } => {
                // The operations change a copy, which replaces the ledger only once they succeed.
                let (mut changed, mut changed_sequence) = (ledger.clone(), *next_sequence);
                let value = operations(&mut Transaction {
                    id: IN_MEMORY_ID,
                    store: Store::InMemory {
                        ledger: &mut changed,
                        next_sequence: &mut changed_sequence,
                    },
                })?;
                *ledger = changed;
                *next_sequence = changed_sequence;
                Ok(value)
            }
            Inner::Shared(shared) => shared.transact(operations),
        }
    }

    /// Stops taking part: deletes this process's rows, removes its lock file and releases the
    /// lock. Dropping the handle does the same, without reporting an error.
    pub fn leave(self) -> Result<(), LedgerError> {
        match self.inner {
            Inner::InMemory { .. } => Ok(()),
            Inner::Shared(mut shared) => shared.leave(),
        }
    }
}

impl Shared {
    fn transact<T>(
        &mut self,
        operations: impl FnOnce(&mut Transaction<'_>) -> Result<T, LedgerError>,
    ) -> Result<T, LedgerError> {
        self.check_database_file()?;
        let transaction = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let registered: bool = transaction.query_row(
            "SELECT EXISTS (SELECT 1 FROM processes WHERE id = ?1)",
            [self.id as i64],
            |row| row.get(0),
        )?;
        if !registered {
            return Err(LedgerError::Failed(anyhow!(
                "this process's row is gone from the machine ledger"
            )));
        }
        let swept = sweep(&transaction, self.id)?;
        let value = operations(&mut Transaction {
            id: self.id,
            store: Store::Shared(&transaction),
        })?;
        transaction.commit()?;
        for lock_path in swept {
            remove_lock_file(&lock_path);
        }
        Ok(value)
    }

    /// Deletes this process's rows, then removes its lock file and releases the lock. Does
    /// nothing once the lock is released. A database file that is not the one opened is
    /// Failed, with nothing deleted, and the lock is released all the same.
    fn leave(&mut self) -> Result<(), LedgerError> {
        let Some(lock) = self.lock.take() else {
            return Ok(());
        };
        let deleted = self.check_database_file().and_then(|()| {
            let transaction = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            delete_rows(&transaction, self.id)?;
            Ok(transaction.commit()?)
        });
        remove_lock_file(&self.lock_path);
        drop(lock);
        deleted
    }

    /// Fails unless the file at the database path is the one this process opened: a
    /// connection keeps working on a file that was deleted or replaced.
    fn check_database_file(&self) -> Result<(), LedgerError> {
        if file_identity(&self.db_path).ok() == Some(self.db_file) {
            return Ok(());
        }
        Err(LedgerError::Failed(anyhow!(
            "{} is not the database file this process opened",
            self.db_path.display()
        )))
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        if let Err(error) = self.leave() {
            debug!("Leaving the machine ledger: {error}");
        }
    }
}

/// The operations of one ledger transaction. Each acts on the calling process's own rows only.
pub struct Transaction<'a> {
    id: u64,
    store: Store<'a>,
}

enum Store<'a> {
    InMemory {
        ledger: &'a mut Ledger,
        next_sequence: &'a mut u64,
    },
    Shared(&'a Connection),
}

impl Transaction<'_> {
    /// Records the CPU grant of a command this process is starting.
    pub fn add_grant(&mut self, recipe: &str, cores: u32) -> Result<(), LedgerError> {
        match &mut self.store {
            Store::InMemory { ledger, .. } => ledger.add_grant(Grant {
                process: self.id,
                recipe: recipe.to_owned(),
                cores,
            }),
            Store::Shared(conn) => {
                conn.execute(
                    "INSERT INTO grants (process_id, recipe, cores) VALUES (?1, ?2, ?3)",
                    params![self.id as i64, recipe, cores],
                )?;
            }
        }
        Ok(())
    }

    /// Deletes the CPU grant of `recipe`, whose command has ended or never started.
    pub fn remove_grant(&mut self, recipe: &str) -> Result<(), LedgerError> {
        match &mut self.store {
            Store::InMemory { ledger, .. } => ledger.remove_grant(self.id, recipe),
            Store::Shared(conn) => {
                conn.execute(
                    "DELETE FROM grants WHERE process_id = ?1 AND recipe = ?2",
                    params![self.id as i64, recipe],
                )?;
            }
        }
        Ok(())
    }

    /// Records the cores this process may still grant.
    pub fn set_capacity_left(&mut self, capacity_left: u32) -> Result<(), LedgerError> {
        match &mut self.store {
            Store::InMemory { ledger, .. } => ledger.add_process(Process {
                id: self.id,
                machine_limit: None,
                idle_bound: 0,
                capacity_left,
            }),
            Store::Shared(conn) => {
                conn.execute(
                    "UPDATE processes SET capacity_left = ?1 WHERE id = ?2",
                    params![capacity_left, self.id as i64],
                )?;
            }
        }
        Ok(())
    }

    /// Queues `recipe` as a waiter and returns its sequence, which is later than that of every
    /// waiter queued before it and never reused.
    pub fn add_waiter(
        &mut self,
        recipe: &str,
        floor: u32,
        ceiling: u32,
    ) -> Result<u64, LedgerError> {
        match &mut self.store {
            Store::InMemory {
                ledger,
                next_sequence,
            } => {
                let sequence = **next_sequence;
                **next_sequence += 1;
                ledger.add_waiter(Waiter {
                    sequence,
                    process: self.id,
                    recipe: recipe.to_owned(),
                    floor,
                    ceiling,
                });
                Ok(sequence)
            }
            Store::Shared(conn) => {
                conn.execute(
                    "INSERT INTO waiters (process_id, recipe, floor, ceiling) VALUES (?1, ?2, ?3, ?4)",
                    params![self.id as i64, recipe, floor, ceiling],
                )?;
                Ok(conn.last_insert_rowid() as u64)
            }
        }
    }

    /// Removes this process's waiter with `sequence`.
    pub fn remove_waiter(&mut self, sequence: u64) -> Result<(), LedgerError> {
        match &mut self.store {
            Store::InMemory { ledger, .. } => ledger.remove_waiter(sequence),
            Store::Shared(conn) => {
                conn.execute(
                    "DELETE FROM waiters WHERE sequence = ?1 AND process_id = ?2",
                    params![sequence as i64, self.id as i64],
                )?;
            }
        }
        Ok(())
    }

    /// Runs admission over the whole ledger and returns the CPU grants this process's waiters
    /// can receive now. Admissions of other processes' waiters only hold their slots during
    /// the calculation; each of those processes reaches them in its own transaction.
    ///
    /// `measurement` is this process's latest idle measurement. It is ignored unless its window
    /// began after the latest idle admission by any process. An idle admission of this
    /// process's waiter records the current time as that of the latest idle admission, in
    /// this transaction, so it holds only if the transaction commits.
    pub fn admit(
        &mut self,
        measurement: Option<Measurement>,
    ) -> Result<Vec<Admission>, LedgerError> {
        let idle_admitted_ms = self.idle_admitted_ms()?;
        let idle = measurement
            .filter(|measurement| measurement.window_began_ms > idle_admitted_ms)
            .map(|measurement| (self.id, measurement.idle_cores));
        let admissions: Vec<Admission> = match &mut self.store {
            Store::InMemory { ledger, .. } => admit(ledger, idle),
            Store::Shared(conn) => admit(&load(conn)?, idle),
        }
        .into_iter()
        .filter(|admission| admission.process == self.id)
        .collect();
        if let Store::Shared(conn) = &self.store
            && admissions.iter().any(|admission| admission.by_idle)
        {
            conn.execute(
                "INSERT INTO meta (key, value) VALUES (?1, ?2)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![IDLE_ADMITTED_MS, wall_clock_ms() as i64],
            )?;
        }
        Ok(admissions)
    }

    /// The wall-clock time, in milliseconds since the Unix epoch, of the latest idle admission
    /// by any process; 0 when there has been none.
    pub fn idle_admitted_ms(&self) -> Result<u64, LedgerError> {
        let Store::Shared(conn) = &self.store else {
            return Ok(0);
        };
        let value: Option<i64> = conn
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [IDLE_ADMITTED_MS],
                |row| row.get(0),
            )
            .optional()?;
        Ok(value.map_or(0, |value| value as u64))
    }
}

/// The wall-clock time in milliseconds since the Unix epoch, which every process of the machine
/// reads alike.
pub(super) fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| {
            u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
        })
}

/// Opens the database in WAL mode and creates its tables.
fn connect(path: &Path) -> Result<Connection, LedgerError> {
    let conn = Connection::open(path)?;
    // On a database not yet in WAL mode the switch fails at once with SQLITE_BUSY, skipping
    // the busy timeout, while another connection is switching too. Retrying succeeds once
    // that switch commits, since the database is then in WAL mode.
    let deadline = Instant::now() + BUSY_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        conn.busy_timeout(remaining)?;
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(error)
                if error.sqlite_error_code() == Some(ErrorCode::DatabaseBusy)
                    && !remaining.is_zero() =>
            {
                std::thread::sleep(remaining.min(Duration::from_millis(10)));
            }
            result => break result?,
        }
    }
    conn.busy_timeout(BUSY_TIMEOUT)?;
    conn.pragma_update(None, "synchronous", "NORMAL")?;
    conn.execute_batch(SCHEMA)?;
    Ok(conn)
}

/// The device and inode of the file at `path`.
fn file_identity(path: &Path) -> anyhow::Result<(u64, u64)> {
    let metadata = fs::metadata(path).with_context(|| format!("cannot read {}", path.display()))?;
    Ok((metadata.dev(), metadata.ino()))
}

/// Creates a lock file for a new random id under `lock_dir` and takes an exclusive lock on it.
fn take_lock(lock_dir: &Path) -> anyhow::Result<(u64, PathBuf, File)> {
    fs::create_dir_all(lock_dir)
        .with_context(|| format!("cannot create {}", lock_dir.display()))?;
    loop {
        let id = new_id();
        let path = lock_dir.join(format!("{id:016x}.lock"));
        // A file already at the path belongs to another id holder: try another id.
        let file = match File::create_new(&path) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            file => file.with_context(|| format!("cannot create {}", path.display()))?,
        };
        if let Err(error) = file.try_lock() {
            remove_lock_file(&path);
            return Err(io::Error::from(error))
                .with_context(|| format!("cannot lock {}", path.display()));
        }
        return Ok((id, path, file));
    }
}

/// A random id for a new process.
fn new_id() -> u64 {
    #[cfg(test)]
    if let Some(id) = tests::NEXT_ID.take() {
        return id;
    }
    rand::random()
}

/// Registers the process `id`, whose lock is already taken, unless another process holds the
/// id or it is retired. Returns whether it registered.
fn register(
    conn: &mut Connection,
    id: u64,
    lock_path: &Path,
    machine_limit: u32,
    overcommit_factor: f64,
    capacity_left: u32,
) -> rusqlite::Result<bool> {
    let transaction = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let taken: bool = transaction.query_row(
        "SELECT EXISTS (SELECT 1 FROM processes WHERE id = ?1)
             OR EXISTS (SELECT 1 FROM retired WHERE id = ?1)",
        [id as i64],
        |row| row.get(0),
    )?;
    if taken {
        return Ok(false);
    }
    transaction.execute(
        "INSERT INTO processes (id, lock_path, machine_limit, overcommit_factor, capacity_left)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id as i64,
            lock_path.as_os_str().as_bytes(),
            machine_limit,
            overcommit_factor,
            capacity_left
        ],
    )?;
    transaction.commit()?;
    Ok(true)
}

/// Deletes the rows of every other process that no longer takes part and returns their lock
/// files, to be removed once the transaction commits.
fn sweep(conn: &Connection, own: u64) -> Result<Vec<PathBuf>, LedgerError> {
    let others = conn
        .prepare("SELECT id, lock_path FROM processes WHERE id != ?1")?
        .query_map([own as i64], |row| {
            Ok((row.get::<_, i64>(0)? as u64, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut swept = Vec::new();
    for (id, lock_path) in others {
        let lock_path = PathBuf::from(OsString::from_vec(lock_path));
        if owner_is_gone(&lock_path) {
            delete_rows(conn, id)?;
            swept.push(lock_path);
        }
    }
    Ok(swept)
}

/// Whether the owner of the lock file at `lock_path` no longer takes part: its lock is free,
/// or the file is gone. A probe that fails otherwise cannot tell, and counts the owner as in.
fn owner_is_gone(lock_path: &Path) -> bool {
    let file = match File::open(lock_path) {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return true,
        Err(error) => {
            debug!("Cannot probe {}: {error}", lock_path.display());
            return false;
        }
    };
    // A lock taken here is released when `file` is dropped on return.
    match file.try_lock() {
        Ok(()) => true,
        Err(TryLockError::WouldBlock) => false,
        Err(TryLockError::Error(error)) => {
            debug!("Cannot probe {}: {error}", lock_path.display());
            false
        }
    }
}

/// Deletes the process `id` with its grants and waiters, and retires the id.
fn delete_rows(conn: &Connection, id: u64) -> rusqlite::Result<()> {
    let id = id as i64;
    conn.execute("DELETE FROM grants WHERE process_id = ?1", [id])?;
    conn.execute("DELETE FROM waiters WHERE process_id = ?1", [id])?;
    conn.execute("DELETE FROM processes WHERE id = ?1", [id])?;
    conn.execute("INSERT OR IGNORE INTO retired (id) VALUES (?1)", [id])?;
    Ok(())
}

/// Removes a lock file no row names any more. A file already gone is fine, and one that
/// cannot be removed is never probed again.
fn remove_lock_file(lock_path: &Path) {
    if let Err(error) = fs::remove_file(lock_path)
        && error.kind() != ErrorKind::NotFound
    {
        debug!("Cannot remove {}: {error}", lock_path.display());
    }
}

/// Reads every process, grant and waiter into an in-memory ledger for [`admit`].
fn load(conn: &Connection) -> rusqlite::Result<Ledger> {
    let mut ledger = Ledger::default();
    let mut processes =
        conn.prepare("SELECT id, machine_limit, overcommit_factor, capacity_left FROM processes")?;
    for process in processes.query_map([], |row| {
        let machine_limit = row.get(1)?;
        Ok(Process {
            id: row.get::<_, i64>(0)? as u64,
            machine_limit: Some(machine_limit),
            idle_bound: idle_bound(machine_limit, row.get(2)?),
            capacity_left: row.get(3)?,
        })
    })? {
        ledger.add_process(process?);
    }
    let mut grants = conn.prepare("SELECT process_id, recipe, cores FROM grants")?;
    for grant in grants.query_map([], |row| {
        Ok(Grant {
            process: row.get::<_, i64>(0)? as u64,
            recipe: row.get(1)?,
            cores: row.get(2)?,
        })
    })? {
        ledger.add_grant(grant?);
    }
    let mut waiters = conn.prepare(
        "SELECT sequence, process_id, recipe, floor, ceiling FROM waiters ORDER BY sequence",
    )?;
    for waiter in waiters.query_map([], |row| {
        Ok(Waiter {
            sequence: row.get::<_, i64>(0)? as u64,
            process: row.get::<_, i64>(1)? as u64,
            recipe: row.get(2)?,
            floor: row.get(3)?,
            ceiling: row.get(4)?,
        })
    })? {
        ledger.add_waiter(waiter?);
    }
    Ok(ledger)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::{Arc, Barrier, mpsc};
    use tempfile::TempDir;
    use test_case::test_case;

    thread_local! {
        /// The id the next registration attempt on this thread uses instead of a random one.
        pub(super) static NEXT_ID: std::cell::Cell<Option<u64>> = const { std::cell::Cell::new(None) };
    }

    fn open(dir: &TempDir, machine_limit: u32) -> Handle {
        Handle::open(dir.path(), machine_limit, 1.0, 9).unwrap()
    }

    /// Opens a handle whose first registration attempt uses `id`.
    fn open_as(dir: &TempDir, id: u64) -> Handle {
        NEXT_ID.set(Some(id));
        open(dir, 4)
    }

    fn capacity_left(dir: &TempDir, id: u64) -> u32 {
        raw(dir)
            .query_row(
                "SELECT capacity_left FROM processes WHERE id = ?1",
                [id as i64],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn shared(handle: &Handle) -> &Shared {
        match &handle.inner {
            Inner::Shared(shared) => shared,
            Inner::InMemory { .. } => panic!("not a shared ledger"),
        }
    }

    fn id(handle: &Handle) -> u64 {
        shared(handle).id
    }

    fn lock_path(handle: &Handle) -> PathBuf {
        shared(handle).lock_path.clone()
    }

    /// Releases the lock as a killed process would, leaving its rows and lock file behind.
    fn kill(mut handle: Handle) {
        if let Inner::Shared(shared) = &mut handle.inner {
            shared.lock = None;
        }
    }

    fn raw(dir: &TempDir) -> Connection {
        Connection::open(dir.path().join("machine.db")).unwrap()
    }

    /// The process `id`'s rows: its process row, grants and waiters.
    fn rows(dir: &TempDir, id: u64) -> [i64; 3] {
        let conn = raw(dir);
        let count = |sql: &str| conn.query_row(sql, [id as i64], |row| row.get(0)).unwrap();
        [
            count("SELECT COUNT(*) FROM processes WHERE id = ?1"),
            count("SELECT COUNT(*) FROM grants WHERE process_id = ?1"),
            count("SELECT COUNT(*) FROM waiters WHERE process_id = ?1"),
        ]
    }

    fn queue(handle: &mut Handle, recipe: &str, floor: u32, ceiling: u32) -> u64 {
        handle
            .transact(|tx| tx.add_waiter(recipe, floor, ceiling))
            .unwrap()
    }

    fn grant(handle: &mut Handle, recipe: &str, cores: u32) {
        handle.transact(|tx| tx.add_grant(recipe, cores)).unwrap();
    }

    /// Runs admission without acting on it, as (sequence, cores).
    fn admitted(handle: &mut Handle) -> Vec<(u64, u32)> {
        handle
            .transact(|tx| tx.admit(None))
            .unwrap()
            .into_iter()
            .map(|admission| (admission.sequence, admission.cores))
            .collect()
    }

    /// The total of CPU grants across processes, read inside a transaction.
    fn total(tx: &Transaction<'_>) -> u32 {
        match &tx.store {
            Store::Shared(conn) => conn
                .query_row("SELECT COALESCE(SUM(cores), 0) FROM grants", [], |row| {
                    row.get(0)
                })
                .unwrap(),
            Store::InMemory { .. } => panic!("not a shared ledger"),
        }
    }

    // Capacity 2, and in the shared ledger a machine limit of 2, so both a grant left in place
    // and capacity left unchanged would hold back the third waiter.
    #[test_case(true ; "shared")]
    #[test_case(false ; "in memory")]
    fn a_transaction_queues_admits_and_releases_its_own_rows(is_shared: bool) {
        let dir = TempDir::new().unwrap();
        let mut handle = if is_shared {
            Handle::open(dir.path(), 2, 1.0, 2).unwrap()
        } else {
            Handle::in_memory(2)
        };
        let [a, b, c] = handle
            .transact(|tx| {
                Ok([
                    tx.add_waiter("a", 1, 1)?,
                    tx.add_waiter("b", 1, 1)?,
                    tx.add_waiter("c", 1, 1)?,
                ])
            })
            .unwrap();
        assert!(a < b && b < c, "sequences {a}, {b}, {c} out of order");

        let first = handle
            .transact(|tx| {
                let admissions = tx.admit(None)?;
                for (admission, recipe) in admissions.iter().zip(["a", "b"]) {
                    tx.remove_waiter(admission.sequence)?;
                    tx.add_grant(recipe, admission.cores)?;
                }
                tx.set_capacity_left(0)?;
                Ok(admissions)
            })
            .unwrap();
        assert_eq!(
            first
                .iter()
                .map(|x| (x.sequence, x.cores))
                .collect::<Vec<_>>(),
            [(a, 1), (b, 1)]
        );

        let after_exit = handle
            .transact(|tx| {
                tx.remove_grant("a")?;
                tx.set_capacity_left(1)?;
                tx.admit(None)
            })
            .unwrap();
        assert_eq!(
            after_exit
                .iter()
                .map(|x| (x.sequence, x.cores))
                .collect::<Vec<_>>(),
            [(c, 1)]
        );
    }

    #[test]
    fn a_freed_slot_goes_to_the_older_waiter_of_another_process() {
        let dir = TempDir::new().unwrap();
        let mut first = open(&dir, 1);
        let mut second = open(&dir, 1);
        grant(&mut first, "build", 1);
        let waiting = queue(&mut second, "test", 1, 1);
        assert_eq!(admitted(&mut second), [], "the only slot is held");
        queue(&mut first, "lint", 1, 1);

        let freed = first
            .transact(|tx| {
                tx.remove_grant("build")?;
                tx.admit(None)
            })
            .unwrap();

        assert_eq!(freed, [], "the second's older waiter holds the freed slot");
        assert_eq!(admitted(&mut second), [(waiting, 1)]);
    }

    #[test_case(true ; "by the process waiting for the slot")]
    #[test_case(false ; "by a third process")]
    fn a_released_lock_gets_its_rows_swept_by_the_next_transaction(by_waiter: bool) {
        let dir = TempDir::new().unwrap();
        let mut dead = open(&dir, 1);
        let mut waiter = open(&dir, 1);
        let mut third = open(&dir, 1);
        grant(&mut dead, "build", 1);
        queue(&mut dead, "lint", 1, 1);
        let waiting = queue(&mut waiter, "test", 1, 1);
        let (dead_id, dead_lock) = (id(&dead), lock_path(&dead));
        kill(dead);
        assert_eq!(rows(&dir, dead_id), [1, 1, 1]);
        let sweeper = if by_waiter { &mut waiter } else { &mut third };

        let admitted_in_sweep = admitted(sweeper);

        assert_eq!(rows(&dir, dead_id), [0, 0, 0]);
        assert!(!dead_lock.exists(), "the dead owner's lock file remains");
        if by_waiter {
            assert_eq!(admitted_in_sweep, [(waiting, 1)]);
        } else {
            assert_eq!(admitted(&mut waiter), [(waiting, 1)]);
        }
    }

    #[test]
    fn a_missing_lock_file_makes_its_owner_dead() {
        let dir = TempDir::new().unwrap();
        let mut owner = open(&dir, 4);
        let mut other = open(&dir, 4);
        grant(&mut owner, "build", 1);
        queue(&mut owner, "lint", 1, 1);
        fs::remove_file(lock_path(&owner)).unwrap();

        other.transact(|_| Ok(())).unwrap();

        assert_eq!(rows(&dir, id(&owner)), [0, 0, 0]);
        assert!(matches!(
            owner.transact(|_| Ok(())),
            Err(LedgerError::Failed(_))
        ));
    }

    #[test]
    fn a_transaction_never_sweeps_its_own_process() {
        let dir = TempDir::new().unwrap();
        let mut owner = open(&dir, 4);
        grant(&mut owner, "build", 1);
        queue(&mut owner, "lint", 1, 1);
        fs::remove_file(lock_path(&owner)).unwrap();

        owner.transact(|_| Ok(())).unwrap();

        assert_eq!(rows(&dir, id(&owner)), [1, 1, 1]);
    }

    #[test_case(false ; "not a directory")]
    #[test_case(true ; "symlink loop")]
    fn a_probe_open_error_leaves_the_rows_alone(symlink_loop: bool) {
        let dir = TempDir::new().unwrap();
        let mut dead = open(&dir, 4);
        let mut other = open(&dir, 4);
        let dead_id = id(&dead);
        grant(&mut dead, "build", 1);
        kill(dead);
        let unprobeable = if symlink_loop {
            let path = dir.path().join("loop");
            std::os::unix::fs::symlink("loop", &path).unwrap();
            path
        } else {
            fs::write(dir.path().join("file"), "").unwrap();
            dir.path().join("file").join("x.lock")
        };
        raw(&dir)
            .execute(
                "UPDATE processes SET lock_path = ?1 WHERE id = ?2",
                params![unprobeable.as_os_str().as_bytes(), dead_id as i64],
            )
            .unwrap();

        other.transact(|_| Ok(())).unwrap();

        assert_eq!(rows(&dir, dead_id), [1, 1, 0]);
    }

    // macOS opens a FIFO that has a writer, then refuses `flock` on it with ENOTSUP.
    #[cfg(target_os = "macos")]
    #[test]
    fn a_probe_lock_error_leaves_the_rows_alone() {
        let dir = TempDir::new().unwrap();
        let mut dead = open(&dir, 4);
        let mut other = open(&dir, 4);
        let dead_id = id(&dead);
        grant(&mut dead, "build", 1);
        kill(dead);
        let fifo = dir.path().join("fifo");
        // Made without spawning a process: a child holds copies of this process's open files
        // until it execs, which would hold other tests' released locks for that long.
        let fifo_path = std::ffi::CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `fifo_path` is a valid NUL-terminated path that outlives the call.
        assert_eq!(unsafe { libc::mkfifo(fifo_path.as_ptr(), 0o600) }, 0);
        // A writer keeps the probe's open from waiting for one.
        let _writer = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo)
            .unwrap();
        let refused = File::open(&fifo).unwrap().try_lock();
        assert!(
            matches!(refused, Err(TryLockError::Error(_))),
            "{refused:?}"
        );
        raw(&dir)
            .execute(
                "UPDATE processes SET lock_path = ?1 WHERE id = ?2",
                params![fifo.as_os_str().as_bytes(), dead_id as i64],
            )
            .unwrap();

        other.transact(|_| Ok(())).unwrap();

        assert_eq!(rows(&dir, dead_id), [1, 1, 0]);
    }

    #[test]
    fn a_lock_file_is_unlinked_only_once_its_sweep_commits() {
        let dir = TempDir::new().unwrap();
        let mut dead = open(&dir, 4);
        let mut other = open(&dir, 4);
        grant(&mut dead, "build", 1);
        let (dead_id, dead_lock) = (id(&dead), lock_path(&dead));
        kill(dead);

        let failed = other.transact(|_| -> Result<(), _> {
            Err(LedgerError::Failed(anyhow!("an operation failed")))
        });

        assert!(matches!(failed, Err(LedgerError::Failed(_))));
        assert_eq!(
            rows(&dir, dead_id),
            [1, 1, 0],
            "the sweep was not rolled back"
        );
        assert!(
            dead_lock.exists(),
            "lock file unlinked by a rolled back sweep"
        );
        other.transact(|_| Ok(())).unwrap();
        assert_eq!(rows(&dir, dead_id), [0, 0, 0]);
        assert!(!dead_lock.exists());
    }

    #[test]
    fn a_waiter_queued_again_gets_a_new_later_sequence() {
        let dir = TempDir::new().unwrap();
        let mut first = open(&dir, 2);
        let mut second = open(&dir, 2);
        let withdrawn = queue(&mut first, "test", 2, 2);
        // A sibling took the capacity its floor needs, so it leaves the queue.
        first
            .transact(|tx| {
                tx.set_capacity_left(1)?;
                tx.remove_waiter(withdrawn)
            })
            .unwrap();
        let other = queue(&mut second, "build", 2, 2);

        let again = first
            .transact(|tx| {
                tx.set_capacity_left(2)?;
                tx.add_waiter("test", 2, 2)
            })
            .unwrap();

        assert!(
            withdrawn < other && other < again,
            "sequences {withdrawn}, {other}, {again} out of order"
        );
        assert_eq!(admitted(&mut first), []);
        assert_eq!(admitted(&mut second), [(other, 2)]);
    }

    #[test]
    fn each_process_sees_free_slots_against_its_own_limit() {
        let dir = TempDir::new().unwrap();
        let mut running = open(&dir, 4);
        let mut lower = open(&dir, 2);
        let mut higher = open(&dir, 4);
        grant(&mut running, "a", 1);
        grant(&mut running, "b", 1);
        let older = queue(&mut lower, "lint", 1, 1);
        let younger = queue(&mut higher, "test", 1, 1);
        assert_eq!(admitted(&mut lower), [], "no slot free under limit 2");
        assert_eq!(admitted(&mut higher), [], "held back by the older waiter");

        running.transact(|tx| tx.remove_grant("a")).unwrap();

        assert_eq!(
            admitted(&mut higher),
            [],
            "still held back by the older waiter"
        );
        lower
            .transact(|tx| {
                let admissions = tx.admit(None)?;
                assert_eq!(admissions.len(), 1);
                tx.remove_waiter(older)?;
                tx.add_grant("lint", 1)
            })
            .unwrap();
        // Grants total 2: none free under limit 2, two under limit 4.
        assert_eq!(admitted(&mut higher), [(younger, 1)]);
    }

    #[test]
    fn a_busy_database_returns_busy_and_the_next_call_succeeds() {
        let dir = TempDir::new().unwrap();
        let mut handle = open(&dir, 4);
        let holder = raw(&dir);
        holder.execute_batch("BEGIN IMMEDIATE").unwrap();

        let start = Instant::now();
        let result = handle.transact(|tx| tx.add_waiter("test", 1, 1));
        let elapsed = start.elapsed();

        assert!(matches!(result, Err(LedgerError::Busy)), "{result:?}");
        assert!(
            elapsed >= Duration::from_millis(200) && elapsed < Duration::from_secs(1),
            "busy after {elapsed:?}"
        );
        holder.execute_batch("ROLLBACK").unwrap();
        assert_eq!(
            rows(&dir, id(&handle)),
            [1, 0, 0],
            "a busy call changed rows"
        );
        queue(&mut handle, "test", 1, 1);
    }

    // An open connection keeps working on a database file that was unlinked, so neither case
    // fails in SQLite itself.
    #[test_case(false ; "deleted")]
    #[test_case(true ; "replaced")]
    fn a_database_file_deleted_or_replaced_is_failed(replaced: bool) {
        let dir = TempDir::new().unwrap();
        let mut handle = open(&dir, 4);
        let path = dir.path().join("machine.db");
        fs::remove_file(&path).unwrap();
        if replaced {
            connect(&path).unwrap();
        }

        let result = handle.transact(|tx| tx.add_waiter("test", 1, 1));

        assert!(matches!(result, Err(LedgerError::Failed(_))), "{result:?}");
    }

    #[test]
    fn leaving_a_deleted_database_is_failed_and_releases_the_lock() {
        let dir = TempDir::new().unwrap();
        let handle = open(&dir, 4);
        let own_lock = lock_path(&handle);
        let probe = File::open(&own_lock).unwrap();
        fs::remove_file(dir.path().join("machine.db")).unwrap();

        let result = handle.leave();

        assert!(matches!(result, Err(LedgerError::Failed(_))), "{result:?}");
        assert!(!own_lock.exists(), "the lock file remains");
        assert!(probe.try_lock().is_ok(), "the lock is still held");
    }

    #[test]
    fn any_other_database_error_is_failed() {
        let dir = TempDir::new().unwrap();
        let mut handle = open(&dir, 4);
        raw(&dir).execute_batch("DROP TABLE waiters").unwrap();

        let result = handle.transact(|tx| tx.add_waiter("test", 1, 1));

        assert!(matches!(result, Err(LedgerError::Failed(_))), "{result:?}");
    }

    #[test]
    fn admissions_only_ever_belong_to_the_caller() {
        let dir = TempDir::new().unwrap();
        let mut handles = [open(&dir, 9), open(&dir, 9), open(&dir, 9)];
        // A dead process's grant stays until a sweep, and every process has queued waiters.
        let mut dead = open(&dir, 9);
        grant(&mut dead, "build", 1);
        kill(dead);
        for round in 0..2 {
            for handle in &mut handles {
                queue(handle, &format!("r{round}"), 1, 3);
            }
        }

        for handle in &mut handles {
            let own = id(handle);
            let admissions = handle.transact(|tx| tx.admit(None)).unwrap();
            assert_eq!(admissions.len(), 2);
            assert!(
                admissions.iter().all(|admission| admission.process == own),
                "{admissions:?} includes another process's waiter"
            );
        }
    }

    #[test]
    fn a_transaction_waits_for_the_one_already_running() {
        let dir = TempDir::new().unwrap();
        let mut first = open(&dir, 9);
        let mut second = open(&dir, 9);
        let (inside_tx, inside_rx) = mpsc::channel();

        let running = std::thread::spawn(move || {
            first.transact(|tx| {
                tx.admit(None)?;
                inside_tx.send(()).unwrap();
                std::thread::sleep(Duration::from_millis(50));
                tx.add_waiter("first", 1, 1)
            })
        });
        inside_rx.recv().unwrap();
        let later = second.transact(|tx| tx.add_waiter("second", 1, 1));
        let earlier = running.join().unwrap();

        let (earlier, later) = (earlier.unwrap(), later.unwrap());
        assert!(earlier < later, "sequences {earlier}, {later} out of order");
    }

    #[test]
    fn concurrent_processes_never_grant_beyond_the_limit() {
        const PROCESSES: usize = 6;
        const RECIPES: usize = 5;
        const LIMIT: u32 = 3;
        let dir = TempDir::new().unwrap();
        let barrier = Arc::new(Barrier::new(PROCESSES));
        let threads: Vec<_> = (0..PROCESSES)
            .map(|_| {
                let (mut handle, barrier) = (open(&dir, LIMIT), barrier.clone());
                std::thread::spawn(move || {
                    let own = id(&handle);
                    barrier.wait();
                    let mut waiting: BTreeMap<u64, String> = loop {
                        match handle.transact(|tx| {
                            (0..RECIPES)
                                .map(|i| {
                                    let recipe = format!("r{i}");
                                    Ok((tx.add_waiter(&recipe, 1, 2)?, recipe))
                                })
                                .collect()
                        }) {
                            Err(LedgerError::Busy) => continue,
                            queued => break queued.unwrap(),
                        }
                    };
                    // Each command runs until the next transaction of its process.
                    let mut running: Vec<String> = Vec::new();
                    let mut ended = 0;
                    while ended < RECIPES {
                        let started = handle.transact(|tx| {
                            for recipe in &running {
                                tx.remove_grant(recipe)?;
                            }
                            let mut started = Vec::new();
                            for admission in tx.admit(None)? {
                                assert_eq!(admission.process, own);
                                let recipe = waiting[&admission.sequence].clone();
                                tx.remove_waiter(admission.sequence)?;
                                tx.add_grant(&recipe, admission.cores)?;
                                started.push((admission.sequence, recipe));
                            }
                            let total = total(tx);
                            assert!(total <= LIMIT, "grants total {total}, above {LIMIT}");
                            Ok(started)
                        });
                        match started {
                            Err(LedgerError::Busy) => continue,
                            started => {
                                ended += running.len();
                                running = started
                                    .unwrap()
                                    .into_iter()
                                    .map(|(sequence, recipe)| {
                                        waiting.remove(&sequence);
                                        recipe
                                    })
                                    .collect();
                            }
                        }
                    }
                })
            })
            .collect();

        for thread in threads {
            thread.join().unwrap();
        }
    }

    #[test_case(true ; "leave")]
    #[test_case(false ; "drop")]
    fn leaving_deletes_the_rows_and_releases_the_lock(explicit: bool) {
        let dir = TempDir::new().unwrap();
        let mut handle = open(&dir, 4);
        grant(&mut handle, "build", 1);
        queue(&mut handle, "lint", 1, 1);
        let (own, own_lock) = (id(&handle), lock_path(&handle));
        let probe = File::open(&own_lock).unwrap();
        assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));

        if explicit {
            handle.leave().unwrap();
        } else {
            drop(handle);
        }

        assert_eq!(rows(&dir, own), [0, 0, 0]);
        assert!(!own_lock.exists(), "the lock file remains");
        assert!(probe.try_lock().is_ok(), "the lock is still held");
    }

    #[test]
    fn an_unusable_lock_directory_leaves_no_process_row() {
        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("machine"), "").unwrap();

        let result = Handle::open(dir.path(), 4, 1.0, 9);

        assert!(matches!(result, Err(LedgerError::Failed(_))), "{result:?}");
        let processes: i64 = raw(&dir)
            .query_row("SELECT COUNT(*) FROM processes", [], |row| row.get(0))
            .unwrap();
        assert_eq!(processes, 0, "a process row without a lock");
    }

    #[test]
    fn the_lock_is_held_before_registration() {
        // `open` gives up after the busy timeout, so a slow machine can miss the window in
        // which it waits on its registration; such an attempt is retried. An `open` that
        // registers before locking never shows a held lock file while it waits.
        let held = (0..5).any(|_| {
            let dir = TempDir::new().unwrap();
            // The database already exists in WAL mode, so `open` blocks only on its
            // registration.
            let holder = connect(&dir.path().join("machine.db")).unwrap();
            holder.execute_batch("BEGIN IMMEDIATE").unwrap();
            let path = dir.path().to_owned();
            let opening = std::thread::spawn(move || Handle::open(&path, 4, 1.0, 9));

            let lock_dir = dir.path().join("machine");
            let lock_file = loop {
                let found = fs::read_dir(&lock_dir)
                    .ok()
                    .and_then(|mut entries| entries.next())
                    .map(|entry| entry.unwrap().path());
                if found.is_some() || opening.is_finished() {
                    break found;
                }
                std::thread::yield_now();
            };
            // Covers the gap between creating the lock file and locking it, so the probe
            // below cannot take the lock first.
            std::thread::sleep(Duration::from_millis(20));
            let held = lock_file.as_ref().is_some_and(|lock_file| {
                let probe = File::open(lock_file).unwrap();
                matches!(probe.try_lock(), Err(TryLockError::WouldBlock))
            }) && !opening.is_finished();

            holder.execute_batch("ROLLBACK").unwrap();
            if let Ok(handle) = opening.join().unwrap() {
                assert_eq!(rows(&dir, id(&handle)), [1, 0, 0]);
                if held {
                    assert_eq!(Some(lock_path(&handle)), lock_file);
                }
            }
            held
        });
        assert!(
            held,
            "the lock file was never held while open waited to register"
        );
    }

    #[test_case(true ; "shared")]
    #[test_case(false ; "in memory")]
    fn a_failed_transaction_keeps_none_of_its_changes(is_shared: bool) {
        let dir = TempDir::new().unwrap();
        let mut handle = if is_shared {
            Handle::open(dir.path(), 2, 1.0, 2).unwrap()
        } else {
            Handle::in_memory(2)
        };
        let waiting = queue(&mut handle, "test", 1, 2);

        let failed = handle.transact(|tx| -> Result<(), _> {
            let admissions = tx.admit(None)?;
            tx.remove_waiter(waiting)?;
            tx.add_grant("test", admissions[0].cores)?;
            tx.set_capacity_left(0)?;
            tx.add_waiter("lint", 1, 1)?;
            Err(LedgerError::Failed(anyhow!("the command failed to start")))
        });

        assert!(matches!(failed, Err(LedgerError::Failed(_))));
        // Still the only waiter, with the whole capacity and no grant held.
        assert_eq!(admitted(&mut handle), [(waiting, 2)]);
    }

    #[test_case(true ; "swept")]
    #[test_case(false ; "left")]
    fn a_retired_id_is_never_registered_again(swept: bool) {
        let dir = TempDir::new().unwrap();
        let former = open(&dir, 4);
        let mut sweeper = open(&dir, 4);
        let (former_id, former_lock) = (id(&former), lock_path(&former));
        // A handle whose rows were swept stays behind; one that left is gone.
        let stale = if swept {
            fs::remove_file(&former_lock).unwrap();
            sweeper.transact(|_| Ok(())).unwrap();
            Some(former)
        } else {
            former.leave().unwrap();
            None
        };

        let later = open_as(&dir, former_id);
        assert!(
            !former_lock.exists(),
            "the refused attempt left its lock file"
        );
        // The former owner's lock file is removed again after the later process registered.
        remove_lock_file(&former_lock);
        sweeper.transact(|_| Ok(())).unwrap();

        assert_ne!(id(&later), former_id);
        assert_eq!(
            rows(&dir, id(&later)),
            [1, 0, 0],
            "a live process was swept"
        );
        if let Some(mut stale) = stale {
            let result = stale.transact(|_| Ok(()));
            assert!(matches!(result, Err(LedgerError::Failed(_))), "{result:?}");
        }
    }

    #[test_case(false ; "with its lock file")]
    #[test_case(true ; "whose lock file is missing")]
    fn an_id_in_use_is_refused(lock_file_missing: bool) {
        let dir = TempDir::new().unwrap();
        let holder = open(&dir, 4);
        let (holder_id, holder_lock) = (id(&holder), lock_path(&holder));
        if lock_file_missing {
            fs::remove_file(&holder_lock).unwrap();
        }

        let later = open_as(&dir, holder_id);

        assert_ne!(id(&later), holder_id);
        assert_eq!(rows(&dir, holder_id), [1, 0, 0]);
        // A refused attempt removes only a lock file it created.
        assert_eq!(holder_lock.exists(), !lock_file_missing);
        if !lock_file_missing {
            let probe = File::open(&holder_lock).unwrap();
            assert!(matches!(probe.try_lock(), Err(TryLockError::WouldBlock)));
        }
        drop(holder);
    }

    #[test]
    fn removing_a_waiter_leaves_another_process_waiter_alone() {
        let dir = TempDir::new().unwrap();
        let mut owner = open(&dir, 4);
        let mut other = open(&dir, 4);
        let waiting = queue(&mut owner, "test", 1, 1);

        other.transact(|tx| tx.remove_waiter(waiting)).unwrap();

        assert_eq!(rows(&dir, id(&owner)), [1, 0, 1]);
    }

    #[test]
    fn setting_capacity_left_leaves_another_process_capacity_alone() {
        let dir = TempDir::new().unwrap();
        let owner = open(&dir, 4);
        let mut other = open(&dir, 4);

        other.transact(|tx| tx.set_capacity_left(1)).unwrap();

        assert_eq!(capacity_left(&dir, id(&owner)), 9);
        assert_eq!(capacity_left(&dir, id(&other)), 1);
    }

    #[test]
    fn removing_a_grant_leaves_another_process_grant_of_the_same_recipe_alone() {
        let dir = TempDir::new().unwrap();
        let mut owner = open(&dir, 4);
        let mut other = open(&dir, 4);
        grant(&mut owner, "build", 1);
        grant(&mut other, "build", 1);

        other.transact(|tx| tx.remove_grant("build")).unwrap();

        assert_eq!(rows(&dir, id(&owner)), [1, 1, 0]);
        assert_eq!(rows(&dir, id(&other)), [1, 0, 0]);
    }

    fn idle(idle_cores: u32, window_began_ms: u64) -> Measurement {
        Measurement {
            idle_cores,
            window_began_ms,
        }
    }

    /// Runs admission with `measurement` in a transaction that is then rolled back, as
    /// (sequence, cores, by idle).
    fn admitted_on(handle: &mut Handle, measurement: Measurement) -> Vec<(u64, u32, bool)> {
        let mut admitted = Vec::new();
        let rolled_back = handle.transact(|tx| -> Result<(), _> {
            admitted = tx
                .admit(Some(measurement))?
                .into_iter()
                .map(|admission| (admission.sequence, admission.cores, admission.by_idle))
                .collect();
            Err(LedgerError::Failed(anyhow!("rolled back")))
        });
        assert!(matches!(rolled_back, Err(LedgerError::Failed(_))));
        admitted
    }

    /// The time of the latest idle admission recorded in the ledger, if any.
    fn idle_admitted(dir: &TempDir) -> Option<u64> {
        raw(dir)
            .query_row(
                "SELECT value FROM meta WHERE key = ?1",
                [IDLE_ADMITTED_MS],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .unwrap()
            .map(|value| value as u64)
    }

    // Limit 2 and factor 2.0, so idle admission lifts the total to at most 4.
    #[test]
    fn a_window_begun_before_the_latest_idle_admission_is_ignored_by_every_handle() {
        let dir = TempDir::new().unwrap();
        let mut handles = [(); 3].map(|()| Handle::open(dir.path(), 2, 2.0, 9).unwrap());
        grant(&mut handles[0], "hold", 2);
        let first = queue(&mut handles[0], "first", 1, 1);
        let before = wall_clock_ms();
        let started = handles[0]
            .transact(|tx| {
                let admissions = tx.admit(Some(idle(8, 1)))?;
                for admission in &admissions {
                    tx.remove_waiter(admission.sequence)?;
                    tx.add_grant("first", admission.cores)?;
                }
                Ok(admissions)
            })
            .unwrap();
        assert_eq!(started.len(), 1);
        assert!(started[0].sequence == first && started[0].by_idle);
        let at = idle_admitted(&dir).expect("the idle admission recorded no time");
        assert!(
            at >= before,
            "recorded {at}, before the transaction at {before}"
        );

        // Grants total 3, so each handle's waiter has room for one more core.
        for handle in &mut handles {
            let waiting = queue(handle, "next", 1, 1);
            assert_eq!(admitted_on(handle, idle(8, at - 1)), []);
            assert_eq!(admitted_on(handle, idle(8, at)), []);
            assert_eq!(admitted_on(handle, idle(8, at + 1)), [(waiting, 1, true)]);
            handle.transact(|tx| tx.remove_waiter(waiting)).unwrap();
        }
        assert_eq!(idle_admitted(&dir), Some(at));
    }

    #[test]
    fn an_idle_admission_rolled_back_records_no_time() {
        let dir = TempDir::new().unwrap();
        let mut handle = Handle::open(dir.path(), 1, 2.0, 9).unwrap();
        grant(&mut handle, "hold", 1);
        let waiting = queue(&mut handle, "test", 1, 1);

        let failed = handle.transact(|tx| -> Result<(), _> {
            let admissions = tx.admit(Some(idle(4, 1)))?;
            assert!(admissions[0].by_idle);
            tx.remove_waiter(waiting)?;
            tx.add_grant("test", admissions[0].cores)?;
            Err(LedgerError::Failed(anyhow!("the command failed to start")))
        });

        assert!(matches!(failed, Err(LedgerError::Failed(_))));
        assert_eq!(idle_admitted(&dir), None);
        assert_eq!(rows(&dir, id(&handle)), [1, 1, 1]);
        assert_eq!(handle.transact(|tx| tx.idle_admitted_ms()).unwrap(), 0);
    }
}
