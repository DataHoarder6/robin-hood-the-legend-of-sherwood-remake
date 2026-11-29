//! Sequence manager selection responsibilities.
use super::*;
use crate::sequence::SequenceElementRef;

impl SequenceManager {
    /// Resolve the current following chain after the owner's completion callback.
    pub(crate) fn live_cascade_target(
        &self,
        sequence_id: SequenceId,
        element_index: usize,
        flags: CascadeFlags,
    ) -> Option<SequenceElementRef> {
        let sequence = self
            .get_sequence(sequence_id)
            .expect("cascade owner sequence missing");
        if flags.contains(CascadeFlags::FOLLOWING) {
            return sequence.live_following_ref(element_index);
        }
        if !flags.contains(CascadeFlags::NEXT_LEVEL) {
            return None;
        }
        let command_level = self
            .get_element(sequence_id, element_index)
            .expect("cascade owner element missing")
            .command_level;
        let mut next = sequence.live_following_ref(element_index);
        let mut visited = HashSet::new();
        while let Some(target) = next {
            assert!(
                visited.insert(target),
                "cycle in following cascade at {target:?}"
            );
            let element = self
                .get_element(target.sequence_id, target.element_index)
                .expect("following cascade target missing");
            if element.command_level != command_level {
                return Some(target);
            }
            next = self
                .get_sequence(target.sequence_id)
                .expect("following sequence missing")
                .live_following_ref(target.element_index);
        }
        None
    }

    // ─── Lookup ─────────────────────────────────────────────────

    /// Get a sequence by ID. O(log N).
    pub fn get_sequence(&self, id: SequenceId) -> Option<&Sequence> {
        self.sequences.get(&id)
    }

    /// Get a mutable sequence by ID. O(log N).
    pub fn get_sequence_mut(&mut self, id: SequenceId) -> Option<&mut Sequence> {
        self.sequences.get_mut(&id)
    }

    /// Reassign a live element at an owner instruction boundary.
    ///
    /// Original PC-on-shoulders movement changes the movement element's owner
    /// from rider to carrier only when the rider receives an instruction. Keep the
    /// derived actor indexes consistent with that pointer mutation.
    pub(crate) fn reassign_element_owner(
        &mut self,
        sequence_id: SequenceId,
        element_index: usize,
        new_owner: EntityId,
    ) {
        let element_ref = SequenceElementRef::new(sequence_id, element_index);
        let (old_owner, state) = self
            .get_element(sequence_id, element_index)
            .map(|element| (element.owner, element.state))
            .unwrap_or_else(|| {
                panic!("cannot reassign missing sequence element {sequence_id:?}/{element_index}")
            });
        let Some(old_owner) = old_owner else {
            panic!("cannot reassign ownerless sequence element {sequence_id:?}/{element_index}")
        };
        if old_owner == new_owner {
            return;
        }

        if Self::is_actor_live_state(state) {
            self.remove_actor_live_ref(old_owner, element_ref);
        }

        self.get_element_mut(sequence_id, element_index)
            .expect("element disappeared during owner reassignment")
            .owner = Some(new_owner);

        if Self::is_actor_live_state(state) {
            self.insert_actor_live_ref(new_owner, element_ref);
        }
    }

    pub(super) fn index_sequence_actor_refs(&mut self, seq_id: SequenceId) {
        let refs: Vec<(EntityId, SequenceElementRef, SequenceState)> = {
            let Some(seq) = self.sequences.get(&seq_id) else {
                return;
            };
            seq.elements
                .iter()
                .enumerate()
                .filter_map(|(elem_idx, elem)| {
                    elem.owner
                        .map(|owner| (owner, SequenceElementRef::new(seq_id, elem_idx), elem.state))
                })
                .collect()
        };

        for (owner, elem_ref, state) in refs {
            if Self::is_actor_live_state(state) {
                self.insert_actor_live_ref(owner, elem_ref);
            }
        }
    }

    /// Read-only iterator over every sequence currently owned by the
    /// manager. Used by engine-layer helpers that need to locate an
    /// actor's currently-executing element across all sequences — we
    /// don't keep a back-pointer on each actor.
    pub fn sequences_iter(&self) -> impl Iterator<Item = &Sequence> + '_ {
        self.sequences.values()
    }

    /// Install an authoritative replay route on the one pending point Seek
    /// created by DropAle. Original computes this route only when the
    /// postponed Seek is instructed, potentially many frames after the input
    /// command was recorded.
    pub(crate) fn inject_recorded_drop_ale_route(
        &mut self,
        actor: EntityId,
        destination: crate::coordinates::MapPoint,
        goal_sector: crate::position_interface::SectorHandle,
        goal_layer: u16,
        recorded_gate_path: crate::gate::RecordedGatePath,
    ) -> Result<(), String> {
        let elements_to_go = &self.elements_to_go;
        let candidates =
            self.sequences
                .iter()
                .flat_map(|(sequence_id, sequence)| {
                    sequence.elements.iter().enumerate().filter_map(
                        move |(element_index, element)| {
                            let SequenceElementData::Movement {
                                destination: element_destination,
                                element: target,
                                flags,
                                post_seek_sequence,
                                ..
                            } = &element.data
                            else {
                                return None;
                            };
                            let is_drop_ale =
                                post_seek_sequence.as_ref().is_some_and(|post_seek| {
                                    post_seek.elements.first().is_some_and(|post_element| {
                                        post_element.command == Command::DropAle
                                    })
                                });
                            if element.owner != Some(actor)
                                || element.command != Command::Seek
                                || !(element.state == SequenceState::Postponed
                                    || elements_to_go.contains(&(*sequence_id, element_index)))
                                || element.point_seek_route_provenance
                                    != PointSeekRouteProvenance::OriginalReplay
                                || target.is_some()
                                || !flags.contains(MoveFlags::SEEK)
                                || !is_drop_ale
                                || element_destination.x.to_bits() != destination.x.to_bits()
                                || element_destination.y.to_bits() != destination.y.to_bits()
                            {
                                return None;
                            }
                            Some((*sequence_id, element_index))
                        },
                    )
                })
                .collect::<Vec<_>>();
        if candidates.len() != 1 {
            return Err(format!(
                "matched {} pending point Seeks at destination ({}, {})",
                candidates.len(),
                destination.x,
                destination.y,
            ));
        }
        let (sequence_id, element_index) = candidates[0];
        let element = self
            .get_element_mut(sequence_id, element_index)
            .expect("recorded DropAle route candidate disappeared before admission");
        if element.point_seek_route_provenance != PointSeekRouteProvenance::OriginalReplay {
            return Err("matching DropAle seek is not owned by Original replay".to_owned());
        }
        if element.recorded_gate_path.is_some() {
            return Err("matching DropAle seek already has a recorded gate route".to_owned());
        }
        let SequenceElementData::Movement { layer, sector, .. } = &mut element.data else {
            unreachable!("recorded DropAle route candidate stopped being movement")
        };
        *sector = Some(goal_sector);
        *layer = goal_layer;
        element.recorded_gate_path = Some(recorded_gate_path);
        Ok(())
    }

    #[cfg(any(test, feature = "original-parity"))]
    pub(crate) fn has_pending_drop_ale_route_candidate(
        &self,
        actor: EntityId,
        destination: crate::coordinates::MapPoint,
    ) -> bool {
        let candidates = self
            .sequences
            .iter()
            .flat_map(|(sequence_id, sequence)| {
                sequence
                    .elements
                    .iter()
                    .enumerate()
                    .map(move |(element_index, element)| (*sequence_id, element_index, element))
            })
            .filter_map(|(sequence_id, element_index, element)| {
                let SequenceElementData::Movement {
                    destination: element_destination,
                    element: target,
                    flags,
                    post_seek_sequence,
                    ..
                } = &element.data
                else {
                    return None;
                };
                let is_drop_ale = post_seek_sequence.as_ref().is_some_and(|post_seek| {
                    post_seek
                        .elements
                        .first()
                        .is_some_and(|post_element| post_element.command == Command::DropAle)
                });
                if element.owner != Some(actor)
                    || element.command != Command::Seek
                    || !(element.state == SequenceState::Postponed
                        || self.elements_to_go.contains(&(sequence_id, element_index)))
                    || element.point_seek_route_provenance
                        != PointSeekRouteProvenance::OriginalReplay
                    || target.is_some()
                    || !flags.contains(MoveFlags::SEEK)
                    || !is_drop_ale
                    || element_destination.x.to_bits() != destination.x.to_bits()
                    || element_destination.y.to_bits() != destination.y.to_bits()
                {
                    return None;
                }
                Some(element.recorded_gate_path.is_some())
            })
            .collect::<Vec<_>>();
        assert!(
            candidates.len() <= 1,
            "recorded DropAle route matched {} pending point Seeks for {actor:?}",
            candidates.len()
        );
        if let Some(already_recorded) = candidates.first() {
            assert!(
                !*already_recorded,
                "pending DropAle point Seek already has a recorded gate route"
            );
            true
        } else {
            false
        }
    }

    pub(crate) fn is_registered_to_go(&self, elem_ref: SequenceElementRef) -> bool {
        self.elements_to_go
            .contains(&(elem_ref.sequence_id, elem_ref.element_index))
            && self
                .get_element_at(elem_ref)
                .is_some_and(|element| element.state != SequenceState::Interrupted)
    }

    /// Borrow the deferred manager FIFO without changing registration.
    pub(crate) fn deferred_elements_to_go(&self) -> &VecDeque<(SequenceId, usize)> {
        &self.elements_to_go
    }

    #[cfg(test)]
    pub(crate) fn v48_elements_to_go(&self) -> Vec<(SequenceId, usize)> {
        self.deferred_elements_to_go().iter().copied().collect()
    }

    /// Get a reference to a specific element within a sequence.
    pub fn get_element(&self, seq_id: SequenceId, elem_idx: usize) -> Option<&SequenceElement> {
        self.get_sequence(seq_id)?.get(elem_idx)
    }

    /// Get a mutable reference to a specific element.
    pub fn get_element_mut(
        &mut self,
        seq_id: SequenceId,
        elem_idx: usize,
    ) -> Option<&mut SequenceElement> {
        self.get_sequence_mut(seq_id)?.get_mut(elem_idx)
    }

    /// [`Self::get_element`] addressed by an element reference.
    pub(crate) fn get_element_at(&self, elem_ref: SequenceElementRef) -> Option<&SequenceElement> {
        self.get_element(elem_ref.sequence_id, elem_ref.element_index)
    }

    /// [`Self::get_element_mut`] addressed by an element reference.
    pub(crate) fn get_element_at_mut(
        &mut self,
        elem_ref: SequenceElementRef,
    ) -> Option<&mut SequenceElement> {
        self.get_element_mut(elem_ref.sequence_id, elem_ref.element_index)
    }

    /// [`Self::push_order_on`] addressed by an element reference.
    pub(crate) fn push_order_at(&mut self, elem_ref: SequenceElementRef, order: Order) {
        self.push_order_on(elem_ref.sequence_id, elem_ref.element_index, order);
    }

    // ─── Launch ─────────────────────────────────────────────────

    /// Assign stable identities and store a sequence before engine execution.
    pub fn insert_sequence(&mut self, mut sequence: Sequence) -> SequenceId {
        assert!(!sequence.is_empty(), "cannot launch an empty sequence");

        // Stamp a deterministic per-engine id over whatever the
        // `Sequence::new()` placeholder allocated. Counter advances
        // here so replay sees identical ids. Same treatment for each
        // element id — the global atomic in `SequenceElement::new`
        // was process-wide and broke rollback.
        let previous_id = sequence.id;
        sequence.id = SequenceId(self.next_sequence_id);
        self.next_sequence_id = self.next_sequence_id.wrapping_add(1);
        for element in sequence.elements.iter_mut() {
            for link in [&mut element.next, &mut element.postponed] {
                if let Some(target) = link
                    && target.sequence_id == previous_id
                {
                    target.sequence_id = sequence.id;
                }
            }
            element.id = self.next_element_id;
            self.next_element_id = self.next_element_id.wrapping_add(1);
        }
        let id = sequence.id;
        tracing::trace!(
            sequence_id = id.0,
            elements = ?sequence
                .elements
                .iter()
                .map(|element| (
                    element.owner,
                    element.command,
                    element.command_level,
                    element.state,
                    element.priority,
                    &element.data,
                ))
                .collect::<Vec<_>>(),
            "launching sequence"
        );
        sequence.launch();

        self.sequences.insert(id, sequence);
        self.index_sequence_actor_refs(id);

        id
    }

    /// Undo the target frame's idle `Wait` allocations on a seat that admits a
    /// command a frame late, so the command's ordinary launch reuses the exact
    /// ids, element ids and `IndexMap` tail the forward tick used (D12 / #83).
    ///
    /// At its target frame the forward tick launches the command *before* the
    /// actor update creates any fallback; a late seat has already created one
    /// `Wait` per idle actor — not only per selected PC. A soldier's Wait can
    /// therefore be the newest slot when the command arrives (#94). Find each
    /// selected actor's Wait from the tail, bound the target frame's
    /// allocations by the oldest match, and reclaim every sequence from there
    /// to the tail. Removing them and rewinding both counters puts the late
    /// seat back at the forward tick's allocator state; the shared
    /// `launch_element` path is then deterministic on both seats and each
    /// reclaimed fallback is re-homed with its state intact.
    ///
    /// TODO(D24): a PC busy with a real order has no target-frame `Wait`, so
    /// no anchor is found and the late launch keeps fresh ids. The frame-175
    /// process diff saw sequence/order churn, but the named engine regression
    /// `two_seat_orientation_late_rewind_matches_at_frame_175` is green when
    /// both seats are compared at one absolute frame, and the host replay has
    /// no snapshot at 175. Do not generalise the anchor rule on a 14-frame
    /// comparison: the process-level divergence is currently pinned on the
    /// driver posting replicated commands while frame cursors are apart
    /// (`ScenarioRun::wait_for_cursors`), not on this allocator. See
    /// `docs/slop/d24-frame175-state-diff.md`.
    pub(crate) fn rewind_latest_wait_slots(&mut self, owners: &[EntityId]) -> Vec<Sequence> {
        assert!(!owners.is_empty(), "cannot rewind no wait slots");

        let newest_first: Vec<SequenceId> = self.sequences.keys().rev().copied().collect();
        let mut reclaim_from: Option<usize> = None;
        for owner in owners {
            let index = newest_first.iter().position(|id| {
                self.sequences.get(id).is_some_and(|seq| {
                    seq.elements.len() == 1
                        && seq.elements[0].command == crate::element::Command::Wait
                        && seq.elements[0].owner == Some(*owner)
                })
            });
            match index {
                Some(index) => {
                    // `newest_first` indices grow older, so the oldest match
                    // is the largest index; everything newer than it belongs
                    // to the same frame and must be reclaimed too.
                    reclaim_from = Some(reclaim_from.map_or(index, |old| old.max(index)));
                }
                None => tracing::warn!(
                    ?owner,
                    "late teleport: no target-frame Wait fallback to rewind"
                ),
            }
        }
        let Some(reclaim_from) = reclaim_from else {
            return Vec::new();
        };

        // Oldest-first, so the caller re-homes the frame's fallbacks in the
        // order the forward seat's actor update created them.
        let anchors: Vec<SequenceId> = newest_first[..=reclaim_from]
            .iter()
            .rev()
            .copied()
            .collect();
        let mut element_ids = Vec::new();
        for anchor in &anchors {
            let seq = self
                .sequences
                .get(anchor)
                .unwrap_or_else(|| panic!("missing target-frame fallback slot {anchor:?}"));
            element_ids.extend(seq.elements.iter().map(|element| element.id));
        }

        let mut removed = Vec::with_capacity(anchors.len());
        for anchor in &anchors {
            let old = self
                .sequences
                .shift_remove(anchor)
                .unwrap_or_else(|| panic!("late command anchor {anchor:?} vanished"));
            for (idx, element) in old.elements.iter().enumerate() {
                if let Some(owner) = element.owner {
                    self.remove_actor_live_ref(owner, SequenceElementRef::new(*anchor, idx));
                }
            }
            removed.push(old);
        }

        // The reclaimed slots must be the newest allocations; otherwise the
        // counters cannot be restored to their target-frame values.
        let max_seq = anchors
            .iter()
            .map(|id| id.0)
            .max()
            .expect("non-empty anchors");
        let max_elem = element_ids
            .iter()
            .copied()
            .max()
            .expect("non-empty elements");
        assert_eq!(
            self.next_sequence_id,
            max_seq.wrapping_add(1),
            "late command's fallback slots are not the newest sequences"
        );
        assert_eq!(
            self.next_element_id,
            max_elem.wrapping_add(1),
            "late command's fallback slots are not the newest elements"
        );
        self.next_sequence_id = anchors
            .iter()
            .map(|id| id.0)
            .min()
            .expect("non-empty anchors");
        self.next_element_id = element_ids.into_iter().min().expect("non-empty elements");
        removed
    }

    /// Re-home the target frame's fallbacks after a late command has claimed
    /// their ids. They keep their state and payload; only their identities
    /// move to fresh allocator slots, appended at the manager's tail so the
    /// forward tick's insertion order is preserved (D12 / #83).
    pub(crate) fn rehome_sequences(&mut self, sequences: Vec<Sequence>) {
        for mut sequence in sequences {
            let old_id = sequence.id;
            let new_id = SequenceId(self.next_sequence_id);
            self.next_sequence_id = self.next_sequence_id.wrapping_add(1);
            for element in sequence.elements.iter_mut() {
                for link in [&mut element.next, &mut element.postponed] {
                    if let Some(target) = link
                        && target.sequence_id == old_id
                    {
                        target.sequence_id = new_id;
                    }
                }
                element.id = self.next_element_id;
                self.next_element_id = self.next_element_id.wrapping_add(1);
            }
            sequence.id = new_id;
            self.sequences.insert(new_id, sequence);
            self.index_sequence_actor_refs(new_id);
        }
    }

    /// Store a single element as a sequence without registering its first level.
    pub fn insert_element(&mut self, mut element: SequenceElement) -> SequenceId {
        element.command_level = 1;
        let mut seq = Sequence::new();
        seq.append_element(element);
        self.insert_sequence(seq)
    }

    /// Register an owned command for instruction at the next FIFO boundary.
    pub(crate) fn register_owned_command(
        &mut self,
        actor: EntityId,
        command: Command,
    ) -> SequenceId {
        let elem = SequenceElement::new_generic(1, command, Some(actor));
        let id = self.insert_element(elem);
        self.sequences
            .get_mut(&id)
            .expect("inserted sequence")
            .next_elements_go();
        self.elements_to_go.push_back((id, 0));
        id
    }

    /// Push an `Order` onto the given element.  Panics if the handle is
    /// stale — callers must hold a live `(seq_id, elem_idx)` for an
    /// element they just launched or are currently dispatching, so a
    /// `None` here means a bug upstream, not a recoverable race.
    pub fn push_order_on(&mut self, seq_id: SequenceId, elem_idx: usize, order: Order) {
        match self.get_element_mut(seq_id, elem_idx) {
            Some(elem) => elem.push_order(order),
            None => panic!(
                "push_order_on: no element at ({:?}, {}) — handle is stale",
                seq_id, elem_idx
            ),
        }
    }

    /// Drop every queued `Order` on the given element, keeping the element
    /// itself live.  Panics on a stale handle for the same reason
    /// [`push_order_on`](Self::push_order_on) does.
    pub fn clear_orders_on(&mut self, elem_ref: SequenceElementRef) {
        match self.get_element_at_mut(elem_ref) {
            Some(elem) => elem.orders.clear(),
            None => panic!(
                "clear_orders_on: no element at ({:?}, {}) — handle is stale",
                elem_ref.sequence_id, elem_ref.element_index
            ),
        }
    }

    /// Whether the actor's original-game-equivalent selected element currently
    /// names a movement element.
    pub fn actor_has_selected_movement<I: Into<EntityId>>(
        &self,
        entities: &crate::entities::Entities,
        actor: I,
    ) -> bool {
        entities
            .current_element_for_actor(actor)
            .and_then(|(sequence_id, element_index)| self.get_element(sequence_id, element_index))
            .is_some_and(|element| element.data.is_movement())
    }

    /// Furthest currently-live movement destination for an actor.  Shift-held
    /// planning uses this as the hypothetical origin when no queued move is
    /// already ahead of it.
    pub fn actor_planned_movement_destination(
        &self,
        actor: impl Into<EntityId>,
    ) -> Option<crate::coordinates::MapPoint> {
        let actor = actor.into();
        let live = self.actor_live.get(&actor)?;
        live.iter().rev().find_map(|element_ref| {
            let element = self.get_element(element_ref.sequence_id, element_ref.element_index)?;
            match &element.data {
                SequenceElementData::Movement { destination, .. } => Some(*destination),
                _ => None,
            }
        })
    }

    /// Find the first in-progress element owned by `actor` that
    /// satisfies `predicate`, filtering the actor's live elements.
    /// Lets callers check the actor's parallel in-progress elements
    /// without scanning every sequence in the manager.
    pub fn in_progress_element_for_actor_matching(
        &self,
        actor: impl Into<EntityId>,
        mut predicate: impl FnMut(&SequenceElement) -> bool,
    ) -> Option<(SequenceId, usize)> {
        let actor = actor.into();
        let set = self.actor_live.get(&actor)?;
        for elem_ref in set {
            let Some(elem) = self.get_element_at(*elem_ref) else {
                panic!("actor_live contains stale element ref {elem_ref:?}");
            };
            if elem.state == SequenceState::InProgress && predicate(elem) {
                return Some((elem_ref.sequence_id, elem_ref.element_index));
            }
        }
        None
    }

    /// Returns true when `actor` owns a not-yet-terminal sequence element
    /// whose command matches `predicate`.
    pub fn has_live_element_for_actor_matching(
        &self,
        actor: impl Into<EntityId>,
        mut predicate: impl FnMut(Command) -> bool,
    ) -> bool {
        self.live_element_for_actor_matching(actor, |elem| predicate(elem.command))
            .is_some()
    }

    pub fn live_element_for_actor_matching(
        &self,
        actor: impl Into<EntityId>,
        mut predicate: impl FnMut(&SequenceElement) -> bool,
    ) -> Option<(SequenceId, usize)> {
        let actor = actor.into();
        let set = self.actor_live.get(&actor)?;
        for elem_ref in set {
            let Some(elem) = self.get_element_at(*elem_ref) else {
                debug_assert!(false, "actor_live contains stale element ref");
                continue;
            };
            if predicate(elem) {
                return Some((elem_ref.sequence_id, elem_ref.element_index));
            }
        }
        None
    }

    /// Returns true when `actor` owns a Todo or InProgress element
    /// whose command matches `predicate`.  Unlike
    /// [`Self::has_live_element_for_actor_matching`], this deliberately
    /// ignores `Postponed` elements: swordfight evaluation checks the
    /// actor's current animation, so a queued/postponed wait-priority
    /// smalltalk element must not suppress fresh smalltalk forever.
    pub fn has_unpostponed_element_for_actor_matching(
        &self,
        actor: impl Into<EntityId>,
        mut predicate: impl FnMut(Command) -> bool,
    ) -> bool {
        let actor = actor.into();
        let Some(set) = self.actor_live.get(&actor) else {
            return false;
        };
        set.iter().any(|elem_ref| {
            let Some(elem) = self.get_element_at(*elem_ref) else {
                debug_assert!(false, "actor_live contains stale element ref");
                return false;
            };
            matches!(elem.state, SequenceState::Todo | SequenceState::InProgress)
                && predicate(elem.command)
        })
    }

    /// Returns true when `actor` owns a Todo or InProgress element
    /// whose full element data matches `predicate`.
    pub fn has_unpostponed_element_for_actor_matching_element(
        &self,
        actor: impl Into<EntityId>,
        mut predicate: impl FnMut(&SequenceElement) -> bool,
    ) -> bool {
        self.live_element_for_actor_matching(actor, |elem| {
            matches!(elem.state, SequenceState::Todo | SequenceState::InProgress) && predicate(elem)
        })
        .is_some()
    }

    /// Peek the actor's current in-progress order — the `Order` at the
    /// front of the owning `SequenceElement`'s `orders` queue.
    pub fn current_order_for_actor<I: Into<EntityId>>(
        &self,
        entities: &crate::entities::Entities,
        actor: I,
    ) -> Option<(SequenceId, usize, &Order)> {
        let (seq_id, elem_idx) = entities.current_element_for_actor(actor)?;
        let order = self.get_element(seq_id, elem_idx)?.current_order()?;
        Some((seq_id, elem_idx, order))
    }
}
