//! What the database handle and the compaction thread share.
//!
//! There are two locks, because they are held for very different lengths of
//! time:
//!
//! - **`manifest`** is held while the set of files changes: a whole flush, or
//!   the last step of a compaction. That can include several fsyncs. It makes
//!   the two take turns, so they never pick the same table number, and the
//!   manifest and the levels always change in the same order.
//! - **`state`** is held only for a moment, to look at or replace what's in
//!   memory. No file is read or written under it. Reads take only this one,
//!   so they never wait for a disk write.
//!
//! Whoever needs both takes `manifest` first. If one thread took them the other
//! way round, each could end up holding the lock the other is waiting for.
//!
//! **How a read sees a consistent set of tables:** `Levels` is never changed
//! while someone else can see it. A read takes a reference to the current one
//! (an `Arc`), lets go of the lock, and uses it for as long as it likes. A
//! compaction puts a *new* `Levels` in its place, which only later reads see.
//! So every read gets all of the old tables or all of the new ones.

use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use super::compaction::{L0_LIMIT, L0_STOP};
use super::Options;
use crate::error::{Error, Result};
use crate::levels::Levels;
use crate::manifest::Manifest;

/// The points between the steps of a flush or compaction, where tests inject a
/// crash or make the thread wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Step {
    /// The table is written but still has its `.tmp` name.
    TableWritten,
    /// The table is durable; the old log is still the current one.
    TableRenamed,
    /// The new log exists; the manifest doesn't list the table yet.
    NewLogCreated,
    /// The manifest lists the table; the old log hasn't been deleted.
    ManifestUpdated,
    /// Compaction: a merged table is written but not fsynced.
    OutputUnfinished,
    /// Compaction: every merged table is fsynced, but they all still have their
    /// `.tmp` names. The manifest isn't locked, so flushes can run here.
    OutputsWritten,
    /// Compaction: one merged table has its real name; more may follow.
    OutputRenamed,
    /// Compaction: every merged table is durable; the manifest doesn't know.
    OutputsRenamed,
    /// Compaction: the manifest has switched to the merged tables; the old
    /// files are all still there.
    SwapRecorded,
    /// Compaction: only some of the old files have been deleted.
    InputDeleted,
}

#[derive(Debug)]
pub(super) struct Shared {
    pub dir: PathBuf,
    pub options: Options,
    manifest: Mutex<Manifest>,
    state: Mutex<State>,
    /// Signalled whenever `state` changes in a way someone may be waiting for:
    /// the compaction thread for work, a writer for room in level 0.
    changed: Condvar,
}

#[derive(Debug, Default)]
struct State {
    /// The current tables. See the module docs for why this is an `Arc`.
    levels: Arc<Levels>,
    /// A compaction is running, including the deletion of its input files.
    compacting: bool,
    /// The database is being closed, so the compaction thread should end.
    closing: bool,
    /// Set if a flush or compaction fails partway; no writes are accepted from
    /// then on. After a flush, the current log may already be covered by a
    /// table, so anything appended to it would be thrown away on the next open.
    /// After a compaction, the manifest may or may not have switched tables.
    /// Reopening settles both.
    failed: bool,
    /// Why, if nobody has been told yet. A compaction has no caller to return
    /// its error to, so it waits here for the next write.
    failure: Option<Error>,
    #[cfg(test)]
    crash_at: Option<Step>,
    #[cfg(test)]
    panic_at: Option<Step>,
    #[cfg(test)]
    pause_at: Option<Step>,
    /// A thread is waiting at `pause_at`.
    #[cfg(test)]
    paused: bool,
}

impl State {
    fn check(&mut self) -> Result<()> {
        if self.failed {
            return Err(self.failure.take().unwrap_or(Error::Poisoned));
        }
        Ok(())
    }
}

impl Shared {
    pub(super) fn new(dir: PathBuf, options: Options, manifest: Manifest, levels: Levels) -> Self {
        Self {
            dir,
            options,
            manifest: Mutex::new(manifest),
            state: Mutex::new(State {
                levels: Arc::new(levels),
                ..State::default()
            }),
            changed: Condvar::new(),
        }
    }

    /// Lock the manifest. Take this before anything that locks `state`.
    ///
    /// A lock is "poisoned" if a thread panicked while holding it, and Rust then
    /// makes everyone else decide what to do. Carrying on is fine here: a panic
    /// in the compaction thread is reported as a failed compaction, which
    /// already stops all writes.
    pub(super) fn manifest(&self) -> MutexGuard<'_, Manifest> {
        self.manifest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Sleep until `changed` is signalled. The lock is released while asleep.
    fn wait<'a>(&self, state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// The tables as they are now. Later changes don't affect the result.
    pub(super) fn levels(&self) -> Arc<Levels> {
        Arc::clone(&self.state().levels)
    }

    /// Change the set of tables. The caller holds the manifest and has recorded
    /// the same change there.
    ///
    /// `Arc::make_mut` is what keeps older snapshots intact: if a read still
    /// has a reference, it copies the `Levels` and changes the copy. That's
    /// cheap, since a `Levels` is only a list of references to open tables.
    pub(super) fn change_levels(&self, change: impl FnOnce(&mut Levels)) {
        change(Arc::make_mut(&mut self.state().levels));
        self.changed.notify_all();
    }

    /// Fails if an earlier flush or compaction failed: with the reason the first
    /// time, and with `Error::Poisoned` from then on.
    pub(super) fn check(&self) -> Result<()> {
        self.state().check()
    }

    /// Accept no more writes, and start no more compactions. If something else
    /// has already failed, its reason is kept: the first one is the real cause.
    pub(super) fn fail(&self, reason: Option<Error>) {
        let mut state = self.state();
        if !state.failed {
            state.failed = true;
            state.failure = reason;
        }
        self.changed.notify_all();
    }

    /// Wait until level 0 has room for another table.
    ///
    /// Without this, a program that writes faster than compaction can merge
    /// would pile up tables forever, and every read would have to ask them all.
    pub(super) fn wait_for_room(&self) -> Result<()> {
        let mut state = self.state();
        loop {
            state.check()?;
            if state.levels.l0.len() < L0_STOP {
                return Ok(());
            }
            state = self.wait(state);
        }
    }

    /// Wait until no compaction is running or due.
    pub(super) fn wait_until_idle(&self) -> Result<()> {
        let mut state = self.state();
        loop {
            state.check()?;
            if !state.compacting && state.levels.l0.len() < L0_LIMIT {
                return Ok(());
            }
            state = self.wait(state);
        }
    }

    /// For the compaction thread: wait until there is something to merge and
    /// return the tables as they are then. `None` means it's time to stop.
    pub(super) fn next_compaction(&self) -> Option<Arc<Levels>> {
        let mut state = self.state();
        state.compacting = false;
        self.changed.notify_all();
        loop {
            if state.closing || state.failed {
                return None;
            }
            if state.levels.l0.len() >= L0_LIMIT {
                state.compacting = true;
                return Some(Arc::clone(&state.levels));
            }
            state = self.wait(state);
        }
    }

    pub(super) fn close(&self) {
        self.state().closing = true;
        self.changed.notify_all();
    }

    pub(super) fn is_closing(&self) -> bool {
        self.state().closing
    }

    /// Does nothing outside tests.
    pub(super) fn crash_point(&self, step: Step) -> Result<()> {
        #[cfg(test)]
        {
            let mut state = self.state();
            // Closing ends a pause, or dropping the database would hang.
            while state.pause_at == Some(step) && !state.closing {
                state.paused = true;
                state = self.wait(state);
            }
            state.paused = false;
            if state.crash_at == Some(step) {
                return Err(Error::Io(std::io::Error::other("injected crash")));
            }
            let panics = state.panic_at == Some(step);
            drop(state);
            assert!(!panics, "injected panic");
        }
        let _ = step;
        Ok(())
    }

    #[cfg(test)]
    pub(super) fn crash_at(&self, step: Step) {
        self.state().crash_at = Some(step);
    }

    #[cfg(test)]
    pub(super) fn panic_at(&self, step: Step) {
        self.state().panic_at = Some(step);
    }

    #[cfg(test)]
    pub(super) fn is_paused(&self) -> bool {
        self.state().paused
    }

    #[cfg(test)]
    pub(super) fn has_failed(&self) -> bool {
        self.state().failed
    }

    /// Make whichever thread reaches `step` wait there. `None` lets it go on.
    #[cfg(test)]
    pub(super) fn pause_at(&self, step: Option<Step>) {
        self.state().pause_at = step;
        self.changed.notify_all();
    }
}
