//! Source-scoped work that must not block the peek's paint loop: listing a machine's panes,
//! re-reading a source's size, and a jump. Each runs on a short-lived thread that owns its
//! result and posts one `Note`; the loop drains the inbox every tick.

use crate::herdr::Source;
use crate::machine::{Machine, Owner, SourceKey};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;

pub enum Note {
    /// One machine's panes for picker round `round`, or why they could not be listed.
    Sources { round: u64, machine: Arc<Machine>, result: Result<Vec<Source>, String> },
    /// The source as its owner reports it now; `None` when the read failed or the pane is gone.
    Sized { key: SourceKey, current: Option<Source> },
    Jumped { key: SourceKey, result: Result<(), String> },
}

pub struct Inbox {
    tx: Sender<Note>,
    rx: Receiver<Note>,
    round: u64,
}

impl Inbox {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel();
        Inbox { tx, rx, round: 0 }
    }

    /// Starts a picker round: every machine's panes load in parallel, so an unreachable one
    /// delays nobody. Returns the round; notes from older rounds are stale.
    pub fn gather(&mut self, machines: &[Arc<Machine>]) -> u64 {
        self.round += 1;
        for machine in machines {
            let (round, tx, machine) = (self.round, self.tx.clone(), Arc::clone(machine));
            std::thread::spawn(move || {
                let result = Owner::Machine(Arc::clone(&machine))
                    .snapshot()
                    .map(|snap| snap.sources)
                    .map_err(|err| err.to_string());
                let _ = tx.send(Note::Sources { round, machine, result });
            });
        }
        self.round
    }

    /// Posts exactly one `Note::Sized`, so the loop can count checks in flight.
    pub fn check_size(&self, source: &Source) {
        let (tx, owner, key) = (self.tx.clone(), source.owner.clone(), source.key());
        std::thread::spawn(move || {
            let current = owner.snapshot().ok().and_then(|snap| snap.sources.into_iter().find(|s| s.pane_id == key.pane_id));
            let _ = tx.send(Note::Sized { key, current });
        });
    }

    pub fn jump(&self, source: &Source) {
        let (tx, owner, key) = (self.tx.clone(), source.owner.clone(), source.key());
        std::thread::spawn(move || {
            let result = owner.focus(&key.pane_id).map_err(|err| err.to_string());
            let _ = tx.send(Note::Jumped { key, result });
        });
    }

    pub fn drain(&self) -> Vec<Note> {
        self.rx.try_iter().collect()
    }
}
