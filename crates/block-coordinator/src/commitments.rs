//!
//! Which bank of a slot is committed. Block machine 0.11 finalizes the ancestors of a finalized
//! slot by guessing the sole bank it has seen for each, which can be a loser whose winner has not
//! arrived yet. So the coordinator decides itself: a bank is committed by its own commitment
//! status, or by a committed child whose parent blockhash names it. The block machine gets only
//! these commitments, and a finalized one only once its whole ancestry is known.
//!

use std::collections::{btree_map::Entry, BTreeMap};

use solana_clock::Slot;
use solana_commitment_config::CommitmentLevel;
use yellowstone_block_machine::event::{BlockMetaEvInfo, SlotStatusKind};

use crate::types::{BankKey, CoordinatorError};

/// A bank's place in the chain, from its BlockMeta.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Debug, Hash))]
struct Identity {
    parent_slot: Slot,
    blockhash: [u8; 32],
    parent_blockhash: [u8; 32],
}

/// A commitment to pass to the block machine.
pub(crate) struct Forward {
    pub key: BankKey,
    pub parent_slot: Option<Slot>,
    pub status: SlotStatusKind,
}

#[derive(Default)]
#[cfg_attr(test, derive(Clone, Debug, PartialEq, Eq, Hash))]
pub(crate) struct Commitments {
    identities: BTreeMap<BankKey, Identity>,
    levels: BTreeMap<BankKey, CommitmentLevel>,
    /// The parent a bank's own status named, for a bank whose BlockMeta has not come yet.
    status_parents: BTreeMap<BankKey, Slot>,
    forwarded: BTreeMap<BankKey, CommitmentLevel>,
}

/// How many slots behind the flush frontier identities and commitments stay.
const FLUSHED_RETENTION: Slot = 512;

const fn rank(level: CommitmentLevel) -> u8 {
    match level {
        CommitmentLevel::Processed => 0,
        CommitmentLevel::Confirmed => 1,
        CommitmentLevel::Finalized => 2,
    }
}

const fn conflict(key: BankKey) -> CoordinatorError {
    CoordinatorError::ConflictingBlockIdentity {
        slot: key.slot,
        bank_id: key.bank_id,
    }
}

impl Commitments {
    /// Keep the bank's identity. A repeated BlockMeta must not change it.
    pub fn note_identity(&mut self, meta: &BlockMetaEvInfo) -> Result<(), CoordinatorError> {
        let key = BankKey::new(meta.slot, meta.bank_id);
        let identity = Identity {
            parent_slot: meta.parent_slot,
            blockhash: meta.blockhash,
            parent_blockhash: meta.parent_blockhash,
        };
        if *self.identities.entry(key).or_insert(identity) != identity {
            return Err(conflict(key));
        }
        Ok(())
    }

    /// Commit `key` at `level`. Returns whether that raised its level. One slot has at most one
    /// committed bank.
    pub fn record(
        &mut self,
        key: BankKey,
        level: CommitmentLevel,
        parent_slot: Option<Slot>,
    ) -> Result<bool, CoordinatorError> {
        if self
            .levels
            .range(BankKey::slot_range(key.slot))
            .any(|(&other, _)| other != key)
        {
            return Err(conflict(key));
        }
        if let Some(parent_slot) = parent_slot {
            self.status_parents.entry(key).or_insert(parent_slot);
        }
        let known = self.levels.entry(key).or_insert(CommitmentLevel::Processed);
        if rank(level) <= rank(*known) {
            return Ok(false);
        }
        *known = level;
        Ok(true)
    }

    pub fn contains(&self, key: BankKey) -> bool { self.levels.contains_key(&key) }

    pub fn has_committed_bank(&self, slot: Slot) -> bool {
        self.levels
            .range(BankKey::slot_range(slot))
            .next()
            .is_some()
    }

    /// How many banks above `frontier` the ledger tracks, and the oldest one's slot. A stream
    /// that commits or describes banks that never flush must still reach the pending-bank limit.
    /// An invalidated or losing bank is resolved, so it does not count. Neither does a commitment
    /// to a slot below every block the stream has shown so far.
    pub fn unflushed(
        &self,
        frontier: Option<Slot>,
        before_stream: impl Fn(Slot) -> bool,
        is_invalidated: impl Fn(BankKey) -> bool,
    ) -> (usize, Option<Slot>) {
        let from = BankKey::first(frontier.map_or(0, |last| last.saturating_add(1)));
        let mut keys: Vec<BankKey> = self
            .identities
            .range(from..)
            .map(|(&key, _)| key)
            // Another bank of the slot committed, so this one lost, tombstone or not.
            .filter(|&key| {
                !is_invalidated(key)
                    && self
                        .levels
                        .range(BankKey::slot_range(key.slot))
                        .all(|(&committed, _)| committed == key)
            })
            .chain(
                self.levels
                    .range(from..)
                    .map(|(&key, _)| key)
                    .filter(|key| !before_stream(key.slot)),
            )
            .collect();
        keys.sort_unstable();
        keys.dedup();
        (keys.len(), keys.first().map(|key| key.slot))
    }

    /// Whether the block machine's status for `key` at `level` is one the coordinator verified.
    pub fn allows(&self, key: BankKey, level: CommitmentLevel) -> bool {
        self.levels
            .get(&key)
            .is_some_and(|&known| rank(level) <= rank(known))
    }

    /// A cleared bank can no longer be a parent.
    pub fn forget(&mut self, key: BankKey) { self.identities.remove(&key); }

    /// Drop what both outputs flushed through, keeping recent blocks so a late child can still
    /// be checked against the parent that flushed.
    pub fn prune_through(&mut self, slot: Slot) {
        let first_kept = BankKey::first(slot.saturating_sub(FLUSHED_RETENTION).saturating_add(1));
        self.identities = self.identities.split_off(&first_kept);
        self.levels = self.levels.split_off(&first_kept);
        self.status_parents = self.status_parents.split_off(&first_kept);
        self.forwarded = self.forwarded.split_off(&first_kept);
    }

    ///
    /// Commit the parents that committed children name by blockhash, and return the commitments
    /// the block machine has not had yet. Every confirm goes first, so the block machine picks
    /// each slot's bank before a finalize roots anything.
    ///
    /// `before_stream` tells whether a slot came before the stream, so its block is not needed.
    pub fn reconcile(
        &mut self,
        frontier: Option<Slot>,
        before_stream: impl Fn(Slot) -> bool,
        is_invalidated: impl Fn(BankKey) -> bool,
    ) -> Result<Vec<Forward>, CoordinatorError> {
        let pending = |slot: Slot| frontier.is_none_or(|last| slot > last);
        let mut queue: Vec<(BankKey, CommitmentLevel)> = self
            .levels
            .iter()
            .filter(|(key, _)| pending(key.slot))
            .map(|(&key, &level)| (key, level))
            .collect();
        while let Some((key, level)) = queue.pop() {
            let Some(identity) = self.identities.get(&key).copied() else {
                continue;
            };
            // Nothing to commit for a parent from before the stream.
            if before_stream(identity.parent_slot) {
                continue;
            }
            let committed = self
                .levels
                .range(BankKey::slot_range(identity.parent_slot))
                .next()
                .map(|(&parent, _)| parent);
            let parent = match committed {
                // A committed parent, flushed or not, must be the block the child names.
                Some(parent) => {
                    let Some(parent_identity) = self.identities.get(&parent) else {
                        continue;
                    };
                    if parent_identity.blockhash != identity.parent_blockhash {
                        return Err(conflict(key));
                    }
                    parent
                },
                None if !pending(identity.parent_slot) => continue,
                None => {
                    let mut named = self
                        .identities
                        .range(BankKey::slot_range(identity.parent_slot))
                        .filter(|(candidate, candidate_identity)| {
                            candidate_identity.blockhash == identity.parent_blockhash
                                && !is_invalidated(**candidate)
                        })
                        .map(|(&candidate, _)| candidate);
                    let (Some(parent), None) = (named.next(), named.next()) else {
                        continue;
                    };
                    parent
                },
            };
            if self.record(parent, level, None)? && pending(parent.slot) {
                queue.push((parent, level));
            }
        }

        let mut forwards = Vec::new();
        let keys: Vec<BankKey> = self.levels.keys().copied().collect();
        for &key in keys.iter().filter(|key| pending(key.slot)) {
            if let Entry::Vacant(forwarded) = self.forwarded.entry(key) {
                forwarded.insert(CommitmentLevel::Confirmed);
                forwards.push(self.forward(key, SlotStatusKind::Confirmed));
            }
        }
        // Finality of a bank that already flushed at confirmed still roots the block machine's
        // fork graph, which only shrinks behind a root.
        for key in keys {
            if self.levels.get(&key) == Some(&CommitmentLevel::Finalized)
                && self.forwarded.get(&key) != Some(&CommitmentLevel::Finalized)
                && self.ancestry_known(key, frontier, &before_stream)
            {
                self.forwarded.insert(key, CommitmentLevel::Finalized);
                forwards.push(self.forward(key, SlotStatusKind::Finalized));
            }
        }
        Ok(forwards)
    }

    fn forward(&self, key: BankKey, status: SlotStatusKind) -> Forward {
        Forward {
            key,
            parent_slot: self
                .identities
                .get(&key)
                .map(|identity| identity.parent_slot)
                .or_else(|| self.status_parents.get(&key).copied()),
            status,
        }
    }

    /// Every ancestor of `key` back to the flushed chain, or to before the stream, is committed
    /// and linked by blockhash.
    fn ancestry_known(
        &self,
        mut key: BankKey,
        frontier: Option<Slot>,
        before_stream: &impl Fn(Slot) -> bool,
    ) -> bool {
        loop {
            let Some(identity) = self.identities.get(&key) else {
                return false;
            };
            if frontier.is_some_and(|last| identity.parent_slot <= last)
                || before_stream(identity.parent_slot)
            {
                return true;
            }
            let Some((&parent, _)) = self
                .levels
                .range(BankKey::slot_range(identity.parent_slot))
                .next()
            else {
                return false;
            };
            if self.identities.get(&parent).is_none_or(|parent_identity| {
                parent_identity.blockhash != identity.parent_blockhash
            }) {
                return false;
            }
            key = parent;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use stateright::{Checker, Model, Property};

    use super::*;

    const PARENT: BankKey = BankKey::first(0);
    const CHILD: BankKey = BankKey::new(2, 0);
    const GRANDCHILD: BankKey = BankKey::new(3, 0);
    const EVENTS: usize = 9;
    const ALL_EVENTS: u16 = (1 << EVENTS) - 1;

    /// Two banks at slot 1, a child at slot 2 that names one of them, the winner, by blockhash,
    /// and a grandchild at slot 3. `before_stream` is fixed to slot 0, as if slot 1's
    /// CreatedBank came first.
    struct Fork;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Event {
        BlockMeta(BankKey),
        Status(BankKey, CommitmentLevel),
    }

    /// One forward: the bank, whether it is a finalize, and its parent slot.
    type Sent = (BankKey, bool, Option<Slot>);

    /// Orders that reach the same ledger, events and forwards merge into one state.
    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    struct State {
        winner: BankKey,
        /// Whether a status names its parent slot. The geyser field is optional.
        status_parents: bool,
        ledger: Commitments,
        /// The events applied so far, as bits in the order of `State::events`.
        seen: u16,
        /// The forwards before the last `reconcile`.
        sent: BTreeSet<Sent>,
        /// What the last `reconcile` returned.
        last: Vec<Sent>,
        conflict: bool,
    }

    impl State {
        fn loser(&self) -> BankKey { BankKey::new(1, 1 - self.winner.bank_id) }

        fn events(&self) -> [Event; EVENTS] {
            [
                Event::BlockMeta(self.winner),
                Event::BlockMeta(self.loser()),
                Event::BlockMeta(CHILD),
                Event::BlockMeta(GRANDCHILD),
                Event::Status(self.winner, CommitmentLevel::Confirmed),
                Event::Status(self.winner, CommitmentLevel::Finalized),
                Event::Status(CHILD, CommitmentLevel::Confirmed),
                Event::Status(CHILD, CommitmentLevel::Finalized),
                Event::Status(GRANDCHILD, CommitmentLevel::Finalized),
            ]
        }

        fn bit(&self, event: Event) -> u16 {
            let index = self.events().iter().position(|&known| known == event);
            1 << index.expect("every action is a model event")
        }

        fn has(&self, event: Event) -> bool { self.seen & self.bit(event) != 0 }

        fn parent(&self, key: BankKey) -> BankKey {
            match key {
                GRANDCHILD => CHILD,
                CHILD => self.winner,
                _ => PARENT,
            }
        }

        /// The bank and its ancestors after slot 0.
        fn chain(&self, key: BankKey) -> Vec<BankKey> {
            std::iter::successors(Some(key), |&bank| Some(self.parent(bank)))
                .take_while(|bank| bank.slot > 0)
                .collect()
        }

        /// The forwards before `last[index]`.
        fn earlier(&self, index: usize) -> impl Iterator<Item = &Sent> {
            self.sent.iter().chain(&self.last[..index])
        }

        fn all_sent(&self) -> impl Iterator<Item = &Sent> { self.earlier(self.last.len()) }
    }

    fn blockhash(key: BankKey) -> [u8; 32] { [(key.slot * 2 + key.bank_id) as u8; 32] }

    fn meta(key: BankKey, parent: BankKey) -> BlockMetaEvInfo {
        BlockMetaEvInfo {
            slot: key.slot,
            parent_slot: parent.slot,
            entries_count: 0,
            executed_transaction_count: 0,
            blockhash: blockhash(key),
            parent_blockhash: blockhash(parent),
            block_time: 0,
            bank_id: key.bank_id,
        }
    }

    impl Model for Fork {
        type Action = Event;
        type State = State;

        fn init_states(&self) -> Vec<State> {
            let mut states = Vec::new();
            for bank_id in [0, 1] {
                for status_parents in [true, false] {
                    states.push(State {
                        winner: BankKey::new(1, bank_id),
                        status_parents,
                        ledger: Commitments::default(),
                        seen: 0,
                        sent: BTreeSet::new(),
                        last: Vec::new(),
                        conflict: false,
                    });
                }
            }
            states
        }

        fn actions(&self, state: &State, actions: &mut Vec<Event>) {
            // The coordinator stops on a conflict, so no event follows it.
            if state.conflict {
                return;
            }
            actions.extend(
                state
                    .events()
                    .into_iter()
                    .filter(|&event| !state.has(event)),
            );
        }

        fn next_state(&self, state: &State, event: Event) -> Option<State> {
            let mut next = state.clone();
            next.seen |= state.bit(event);
            next.sent.extend(next.last.drain(..));

            // The coordinator reconciles after each status and each BlockMeta the wrapper accepts.
            let applied = match event {
                Event::BlockMeta(key) => next.ledger.note_identity(&meta(key, state.parent(key))),
                Event::Status(key, level) => {
                    let parent_slot = state.status_parents.then_some(key.slot - 1);
                    next.ledger.record(key, level, parent_slot).map(|_| ())
                },
            };
            match applied.and_then(|()| next.ledger.reconcile(None, |slot| slot == 0, |_| false)) {
                Ok(forwards) => {
                    next.last = forwards
                        .into_iter()
                        .map(|forward| {
                            let finalized = forward.status == SlotStatusKind::Finalized;
                            (forward.key, finalized, forward.parent_slot)
                        })
                        .collect();
                },
                Err(_) => next.conflict = true,
            }
            Some(next)
        }

        fn properties(&self) -> Vec<Property<Self>> {
            vec![
                // `reconcile` returns only the commitments the block machine has not had yet.
                Property::always(
                    "each commitment is forwarded at most once",
                    |_, state: &State| {
                        state
                            .last
                            .iter()
                            .enumerate()
                            .all(|(index, &(key, finalized, _))| {
                                state
                                    .earlier(index)
                                    .all(|sent| (sent.0, sent.1) != (key, finalized))
                            })
                    },
                ),
                // A bank gets its level from its own status or from a descendant's status.
                Property::always(
                    "a forward has a status at its level on its bank or a descendant",
                    |_, state: &State| {
                        state.last.iter().all(|&(key, finalized, _)| {
                            state.events().into_iter().any(|event| match event {
                                Event::Status(bank, level) => {
                                    state.has(event)
                                        && state.chain(bank).contains(&key)
                                        && (!finalized || level == CommitmentLevel::Finalized)
                                },
                                Event::BlockMeta(_) => false,
                            })
                        })
                    },
                ),
                // The block machine must pick each slot's bank before a finalize roots anything.
                Property::always(
                    "a finalize comes after the confirms of its bank and its ancestors",
                    |_, state: &State| {
                        state
                            .last
                            .iter()
                            .enumerate()
                            .filter(|(_, sent)| sent.1)
                            .all(|(index, sent)| {
                                state.chain(sent.0).into_iter().all(|bank| {
                                    state
                                        .earlier(index)
                                        .any(|&(key, finalized, _)| key == bank && !finalized)
                                })
                            })
                    },
                ),
                // Block machine 0.11 finalizes the ancestors too, each by the sole bank it has
                // seen, which can be a loser.
                Property::always(
                    "a finalize waits for the BlockMeta of its bank and its ancestors",
                    |_, state: &State| {
                        state.last.iter().filter(|sent| sent.1).all(|sent| {
                            state
                                .chain(sent.0)
                                .into_iter()
                                .all(|bank| state.has(Event::BlockMeta(bank)))
                        })
                    },
                ),
                // A status names the parent of a bank whose BlockMeta has not come yet.
                Property::always(
                    "a forward names the parent slot once the ledger knows it",
                    |_, state: &State| {
                        state.last.iter().all(|&(key, _, parent_slot)| {
                            let known = state.has(Event::BlockMeta(key)) || state.status_parents;
                            parent_slot == known.then_some(key.slot - 1)
                        })
                    },
                ),
                // The child names the winner by blockhash, so the loser never commits.
                Property::always("the loser is never committed", |_, state: &State| {
                    !state.ledger.contains(state.loser())
                }),
                Property::always("consistent events raise no conflict", |_, state: &State| {
                    !state.conflict
                }),
                Property::always(
                    "after all events, all 6 commitments are forwarded",
                    |_, state: &State| {
                        if state.seen != ALL_EVENTS {
                            return true;
                        }
                        let sent: BTreeSet<(BankKey, bool)> = state
                            .all_sent()
                            .map(|&(key, finalized, _)| (key, finalized))
                            .collect();
                        let banks = [state.winner, CHILD, GRANDCHILD];
                        sent == banks
                            .into_iter()
                            .flat_map(|bank| [(bank, false), (bank, true)])
                            .collect()
                    },
                ),
                Property::sometimes("all events are applied", |_, state: &State| {
                    state.seen == ALL_EVENTS
                }),
                Property::sometimes(
                    "one call forwards a confirm and a finalize",
                    |_, state: &State| {
                        state.last.first().is_some_and(|sent| !sent.1)
                            && state.last.last().is_some_and(|sent| sent.1)
                    },
                ),
                Property::sometimes(
                    "a finalize waits for a missing BlockMeta two slots back",
                    |_, state: &State| {
                        state.has(Event::Status(GRANDCHILD, CommitmentLevel::Finalized))
                            && state.has(Event::Status(state.winner, CommitmentLevel::Confirmed))
                            && state.has(Event::BlockMeta(GRANDCHILD))
                            && state.has(Event::BlockMeta(CHILD))
                            && !state.has(Event::BlockMeta(state.winner))
                            && !state
                                .all_sent()
                                .any(|&(key, finalized, _)| key == GRANDCHILD && finalized)
                    },
                ),
                Property::sometimes(
                    "the child alone finalizes the winner",
                    |_, state: &State| {
                        !state.has(Event::Status(state.winner, CommitmentLevel::Finalized))
                            && state
                                .all_sent()
                                .any(|&(key, finalized, _)| key == state.winner && finalized)
                    },
                ),
                Property::sometimes(
                    "the child is committed with only the loser's BlockMeta in",
                    |_, state: &State| {
                        state.ledger.contains(CHILD)
                            && !state.ledger.contains(state.winner)
                            && state.has(Event::BlockMeta(state.loser()))
                            && state.has(Event::BlockMeta(CHILD))
                            && !state.has(Event::BlockMeta(state.winner))
                    },
                ),
                Property::sometimes(
                    "a forward goes out before its bank's BlockMeta",
                    |_, state: &State| {
                        state
                            .last
                            .iter()
                            .any(|&(key, ..)| !state.has(Event::BlockMeta(key)))
                    },
                ),
            ]
        }
    }

    #[test]
    fn reconcile_keeps_its_contract_in_every_event_order() {
        let checker = Fork.checker().spawn_bfs().join();
        checker.assert_properties();
    }

    /// Inconsistent input, which the model leaves out. The child names a slot 1 bank with no
    /// BlockMeta, so the call skips it. Then the sibling commits the other bank in that call.
    #[test]
    fn finalize_waits_when_a_sibling_commits_a_bank_the_child_does_not_name() {
        let other = BankKey::new(1, 0);
        let named = BankKey::new(1, 1);
        let sibling = BankKey::new(2, 0);
        let child = BankKey::new(3, 0);
        let mut ledger = Commitments::default();
        ledger.note_identity(&meta(other, PARENT)).unwrap();
        ledger.note_identity(&meta(sibling, other)).unwrap();
        ledger.note_identity(&meta(child, named)).unwrap();
        ledger
            .record(sibling, CommitmentLevel::Confirmed, Some(1))
            .unwrap();
        ledger
            .record(child, CommitmentLevel::Finalized, Some(1))
            .unwrap();

        // The second call reports the conflict, and no finalize goes out before it.
        let reconcile =
            |ledger: &mut Commitments| ledger.reconcile(None, |slot| slot == 0, |_| false);
        let result = reconcile(&mut ledger).and_then(|forwards| {
            assert!(forwards
                .iter()
                .all(|forward| forward.status != SlotStatusKind::Finalized));
            reconcile(&mut ledger)
        });
        assert!(matches!(
            result,
            Err(CoordinatorError::ConflictingBlockIdentity {
                slot: 3,
                bank_id: 0
            })
        ));
    }

    #[test]
    fn duplicate_blockhash_waits_for_invalidation_before_committing_parent() {
        let bank_a = BankKey::new(1, 0);
        let bank_b = BankKey::new(1, 1);
        let child = BankKey::new(2, 0);
        let shared_hash = [0xaa; 32];

        let mut meta_a = meta(bank_a, PARENT);
        meta_a.blockhash = shared_hash;
        let mut meta_b = meta(bank_b, PARENT);
        meta_b.blockhash = shared_hash;
        let mut meta_child = meta(child, bank_a);
        meta_child.parent_blockhash = shared_hash;

        let mut ledger = Commitments::default();
        ledger.note_identity(&meta_a).unwrap();
        ledger.note_identity(&meta_b).unwrap();
        ledger.note_identity(&meta_child).unwrap();
        ledger
            .record(child, CommitmentLevel::Confirmed, Some(1))
            .unwrap();

        // Both candidates are live: neither may be committed.
        let forwards = ledger.reconcile(None, |slot| slot == 0, |_| false).unwrap();
        assert!(!ledger.contains(bank_a) && !ledger.contains(bank_b));
        assert_eq!(forwards.len(), 1);
        assert_eq!(forwards[0].key, child);

        // Once bank_a is invalidated, bank_b is the unique live match and gets committed.
        let forwards = ledger
            .reconcile(None, |slot| slot == 0, |key| key == bank_a)
            .unwrap();
        assert!(!ledger.contains(bank_a));
        assert!(ledger.contains(bank_b));
        assert!(forwards
            .iter()
            .any(|f| f.key == bank_b && f.status == SlotStatusKind::Confirmed));
    }

    #[test]
    fn finalize_stops_ancestry_walk_at_flush_frontier() {
        let parent = BankKey::new(1, 0);
        let child = BankKey::new(2, 0);
        let mut ledger = Commitments::default();
        ledger.note_identity(&meta(child, parent)).unwrap();
        ledger
            .record(child, CommitmentLevel::Finalized, Some(1))
            .unwrap();

        let forwards = ledger
            .reconcile(Some(1), |slot| slot == 0, |_| false)
            .unwrap();

        assert!(
            forwards
                .iter()
                .any(|f| f.key == child && f.status == SlotStatusKind::Finalized),
            "expected child finalize once parent_slot <= frontier",
        );
    }

    /// The model test passes even when the ancestry walk stops after one parent.
    #[test]
    fn one_reconcile_commits_the_whole_named_ancestry() {
        let winner = BankKey::new(1, 0);
        let mut ledger = Commitments::default();
        ledger.note_identity(&meta(winner, PARENT)).unwrap();
        ledger.note_identity(&meta(CHILD, winner)).unwrap();
        ledger.note_identity(&meta(GRANDCHILD, CHILD)).unwrap();
        ledger
            .record(GRANDCHILD, CommitmentLevel::Finalized, None)
            .unwrap();

        // A confirm and a finalize each for the winner, CHILD and GRANDCHILD.
        let forwards = ledger.reconcile(None, |slot| slot == 0, |_| false).unwrap();
        assert_eq!(forwards.len(), 6);
    }

    #[test]
    fn unflushed_skips_an_invalidated_bank() {
        let mut ledger = Commitments::default();
        ledger
            .note_identity(&meta(BankKey::new(5, 0), PARENT))
            .unwrap();

        assert_eq!(ledger.unflushed(None, |_| false, |_| true), (0, None));
    }
}
