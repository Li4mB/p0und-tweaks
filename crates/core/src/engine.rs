//! Applies and reverts tweaks, journalling every change first.

use std::collections::HashMap;

use crate::journal::{Journal, JournalEntry, NewEntry, Scope};
use crate::state::{StateKey, SysError, SystemState};
use crate::tweak::TweakSpec;

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    /// Reading the original value failed; nothing was written for that key.
    #[error("could not read current value: {0}")]
    Read(SysError),
    /// The journal could not record the intent; the change was not made.
    #[error("journal error: {0}")]
    Journal(String),
    /// A write failed. `applied` holds the ids journalled so far, including
    /// the failed one; they stay pending so the caller can revert them.
    #[error("write failed after journalling entries {applied:?}: {source}")]
    Write { applied: Vec<u64>, source: SysError },
    #[error("no journal entry with id {0}")]
    UnknownEntry(u64),
    /// The entry's key text does not parse; the entry stays pending.
    #[error("journal entry {0} has an unparseable key: {1}")]
    BadKey(u64, String),
    /// Restoring the original failed; the entry stays pending.
    #[error("could not restore journal entry {id}: {source}")]
    Restore { id: u64, source: SysError },
    /// A key in the spec has no text form, so it could never be reverted.
    /// Nothing was journalled or written.
    #[error("key cannot be journalled (no text form): {0}")]
    UnserialisableKey(String),
    /// A newer pending entry for the same key must be reverted first;
    /// restoring this one now would leave the key at a wrong value.
    #[error("blocked by newer entry {newer} for the same key (entry {id})")]
    BlockedByNewer { id: u64, newer: u64 },
}

/// Outcome of [`Engine::revert_where`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevertReport {
    pub reverted: usize,
    /// Entry id and the reason it could not be reverted.
    pub failed: Vec<(u64, String)>,
}

pub struct Engine<'a, S: SystemState> {
    sys: &'a mut S,
    journal: &'a mut Journal,
}

impl<'a, S: SystemState> Engine<'a, S> {
    pub fn new(sys: &'a mut S, journal: &'a mut Journal) -> Self {
        Engine { sys, journal }
    }

    /// Apply every `(key, value)` of `spec` in order and return the journal
    /// ids, one per key.
    ///
    /// Every key is first checked to have a text form that parses back to
    /// the same key; if any does not, [`EngineError::UnserialisableKey`] is
    /// returned and NOTHING is journalled or written. Then, for each key, the
    /// original value is read and the intent is journalled (fsynced) BEFORE
    /// the write. If a write fails, nothing is rolled back: the entries
    /// journalled so far stay pending and are returned in
    /// [`EngineError::Write`], so the caller can `revert_where`.
    pub fn apply(&mut self, spec: &TweakSpec, scope: Scope) -> Result<Vec<u64>, EngineError> {
        let mut texts = Vec::with_capacity(spec.sets.len());
        for (key, _) in &spec.sets {
            texts.push(journal_text(key)?);
        }

        let mut ids = Vec::with_capacity(spec.sets.len());
        for ((key, value), text) in spec.sets.iter().zip(texts) {
            let original = self.sys.read(key).map_err(EngineError::Read)?;
            let id = self
                .journal
                .record_intent(NewEntry {
                    tweak_id: spec.id.to_string(),
                    scope,
                    key: text,
                    original,
                    applied: value.clone(),
                })
                .map_err(|e| EngineError::Journal(e.to_string()))?;
            ids.push(id);
            if let Err(source) = self.sys.write(key, value) {
                return Err(EngineError::Write {
                    applied: ids,
                    source,
                });
            }
        }
        Ok(ids)
    }

    /// Apply one `value` to `key` and return its journal id.
    ///
    /// Like [`Engine::apply`] for a single key, except for the original:
    /// `None` reads it from the system (exactly as `apply` does), while
    /// `Some(x)` journals `x` as the original without reading (`Some(None)`
    /// means "absent": revert removes the key). The dev-mode controller needs
    /// this for a process that inherited its parent's demotion, whose own
    /// read-back is not the value to restore.
    ///
    /// Same guarantees as `apply`: the key must round-trip through its text
    /// form or [`EngineError::UnserialisableKey`] is returned with nothing
    /// journalled or written; the intent is journalled (fsynced) BEFORE the
    /// write; a failed write returns [`EngineError::Write`] with the id,
    /// which stays pending so a revert restores the original.
    pub fn apply_value(
        &mut self,
        tweak_id: &str,
        scope: Scope,
        key: &StateKey,
        value: &str,
        original: Option<Option<String>>,
    ) -> Result<u64, EngineError> {
        let text = journal_text(key)?;
        let original = match original {
            Some(o) => o,
            None => self.sys.read(key).map_err(EngineError::Read)?,
        };
        let id = self
            .journal
            .record_intent(NewEntry {
                tweak_id: tweak_id.to_string(),
                scope,
                key: text,
                original,
                applied: value.to_string(),
            })
            .map_err(|e| EngineError::Journal(e.to_string()))?;
        if let Err(source) = self.sys.write(key, value) {
            return Err(EngineError::Write {
                applied: vec![id],
                source,
            });
        }
        Ok(id)
    }

    /// The system backend, read-only (for reading current values).
    pub fn sys(&self) -> &S {
        self.sys
    }

    /// The journal, read-only (for checking whether an entry is still
    /// pending).
    pub fn journal(&self) -> &Journal {
        self.journal
    }

    /// Undo one journal entry: write back its original, or remove the key if
    /// it did not exist, then mark the entry reverted.
    ///
    /// Revert is unconditional: the original is restored even if the current
    /// value differs from what was applied (something else may have changed
    /// it since). An already-reverted entry is a no-op `Ok`. On any failure
    /// the entry stays pending.
    ///
    /// Refuses with [`EngineError::BlockedByNewer`] while a newer pending
    /// entry exists for the same key text: restoring the older original first
    /// and the newer one later would leave the key at an intermediate value.
    /// Revert newest first (as `revert_where` does).
    pub fn revert_entry(&mut self, id: u64) -> Result<(), EngineError> {
        let entry = self
            .journal
            .entry(id)
            .ok_or(EngineError::UnknownEntry(id))?;
        if entry.reverted {
            return Ok(());
        }
        if let Some(newer) = self
            .journal
            .pending()
            .into_iter()
            .find(|e| e.key == entry.key && e.id > id)
        {
            return Err(EngineError::BlockedByNewer {
                id,
                newer: newer.id,
            });
        }
        let key = StateKey::from_text(&entry.key)
            .ok_or_else(|| EngineError::BadKey(id, entry.key.clone()))?;
        let restored = match &entry.original {
            Some(orig) => self.sys.write(&key, orig),
            None => self.sys.remove(&key),
        };
        restored.map_err(|source| EngineError::Restore { id, source })?;
        self.journal
            .mark_reverted(id)
            .map_err(|e| EngineError::Journal(e.to_string()))
    }

    /// Revert every pending entry matching `f`, newest first, so a key set
    /// twice ends at its oldest original. Never stops at a failure, with one
    /// exception per key: once an entry for a key fails, every older entry
    /// for the same key is skipped and reported in `failed` as blocked by the
    /// newer one (it stays pending), because restoring it would leave the key
    /// at a wrong intermediate value. Other keys carry on.
    pub fn revert_where(&mut self, f: impl Fn(&JournalEntry) -> bool) -> RevertReport {
        let mut ids: Vec<u64> = self
            .journal
            .pending()
            .into_iter()
            .filter(|e| f(e))
            .map(|e| e.id)
            .collect();
        ids.sort_unstable_by(|a, b| b.cmp(a));

        let mut report = RevertReport {
            reverted: 0,
            failed: Vec::new(),
        };
        // Key text -> id of the newest entry for it that failed to revert.
        let mut failed_keys: HashMap<String, u64> = HashMap::new();
        for id in ids {
            let key_text = self.journal.entry(id).map(|e| e.key.clone());
            if let Some(&newer) = key_text.as_ref().and_then(|k| failed_keys.get(k)) {
                let msg = EngineError::BlockedByNewer { id, newer }.to_string();
                report.failed.push((id, msg));
                continue;
            }
            match self.revert_entry(id) {
                Ok(()) => report.reverted += 1,
                Err(e) => {
                    if let Some(k) = key_text {
                        failed_keys.insert(k, id);
                    }
                    report.failed.push((id, e.to_string()));
                }
            }
        }
        report
    }
}

/// The journal text of `key`, refused unless it parses back to the same key:
/// a key with no faithful text form could never be reverted.
fn journal_text(key: &StateKey) -> Result<String, EngineError> {
    match key.try_to_text() {
        Some(t) if StateKey::from_text(&t).as_ref() == Some(key) => Ok(t),
        _ => Err(EngineError::UnserialisableKey(format!("{key:?}"))),
    }
}
