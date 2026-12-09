//! Order-equivalence and count-based performance tests for the owner walk.
//!
//! The reference walk in `tick.rs` is the pre-index loop verbatim; the property
//! test drives both walks through the same scripted mutations and compares
//! everything gameplay can observe.

use std::collections::BTreeMap;

use super::*;
use crate::element::{ElementFx, Entity, EntityId};
use crate::engine::{EngineInner, TickCtx};

/// Deterministic local RNG so the property test never depends on the sim RNG.
struct SplitMix64(u64);

impl SplitMix64 {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        assert!(bound > 0, "SplitMix64::below needs a non-empty range");
        (self.next_u64() % bound as u64) as usize
    }
}

fn default_fx() -> Entity {
    Entity::Fx(ElementFx {
        element: Default::default(),
        fx: Default::default(),
    })
}

/// Mutations a visited owner may perform, seeded identically for both walks:
/// remove the current owner, an earlier visited id, a later unvisited id or an
/// id created earlier in the walk; create an FX; or publish a reserved-order
/// parent after its synchronous child (the purse pattern).
fn scripted_owner_hook(seed: u64) -> impl FnMut(&mut EngineInner, EntityId) {
    let mut rng = SplitMix64::new(seed ^ 0xA11CE);
    let mut visited: Vec<EntityId> = Vec::new();
    let mut created: Vec<EntityId> = Vec::new();
    move |engine: &mut EngineInner, owner: EntityId| {
        visited.push(owner);
        match rng.next_u64() % 8 {
            0 | 1 => {}
            2 => engine.remove_entity(owner),
            3 => {
                if !visited.is_empty() {
                    let index = rng.below(visited.len());
                    engine.remove_entity(visited[index]);
                }
            }
            4 => {
                let unvisited = engine
                    .world
                    .entities
                    .occupied()
                    .map(|(id, _)| id)
                    .filter(|id| !visited.contains(id))
                    .collect::<Vec<_>>();
                if !unvisited.is_empty() {
                    let index = rng.below(unvisited.len());
                    engine.remove_entity(unvisited[index]);
                }
            }
            5 => {
                if !created.is_empty() {
                    let index = rng.below(created.len());
                    engine.remove_entity(created[index]);
                }
            }
            6 => created.push(engine.add_test_entity(default_fx())),
            _ => {
                let order = engine.world.reserve_next_original_creation_order();
                created.push(engine.add_test_entity(default_fx()));
                created.push(engine.add_entity_with_reserved_creation_order(default_fx(), order));
            }
        }
    }
}

/// Twelve FX owners with a shuffled permutation of unique orders, plus a
/// duplicate for a few seeds to exercise the slot tie-break.
fn twelve_owner_engine(seed: u64) -> EngineInner {
    let mut engine = EngineInner::new();
    engine.set_actors_frozen(true);
    for _ in 0..12 {
        engine.add_test_entity(default_fx());
    }
    let ids = engine
        .world
        .entities
        .occupied()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    let mut orders = (100u32..112).collect::<Vec<_>>();
    let mut shuffle = SplitMix64::new(seed ^ 0x5EED_5EED);
    for i in (1..orders.len()).rev() {
        let j = shuffle.below(i + 1);
        orders.swap(i, j);
    }
    if seed % 4 == 0 {
        orders[0] = orders[1];
    }
    engine.world.install_original_creation_orders(
        ids.iter().copied().zip(orders).collect::<BTreeMap<_, _>>(),
        200,
    );
    engine
}

#[test]
fn owner_walk_matches_reference_order_on_shuffled_creation_and_removal() {
    for seed in 0..64 {
        let mut base = twelve_owner_engine(seed);
        let assets = base.test_runtime_assets();
        let mut reference = base.clone();
        let mut candidate = base.clone();
        let reference_sim = crate::sim_rng::test_context();
        let candidate_sim = crate::sim_rng::test_context();

        let (_, reference_visits) = capture_ordered_gameplay_entities(|| {
            reference.tick_actor_owner_envelopes_reference_with_owner_hook(
                TickCtx::new(&reference_sim, &assets),
                scripted_owner_hook(seed),
            )
        });
        let (_, candidate_visits) = capture_ordered_gameplay_entities(|| {
            candidate.tick_actor_owner_envelopes_with_test_owner_hook(
                TickCtx::new(&candidate_sim, &assets),
                scripted_owner_hook(seed),
            )
        });

        assert_eq!(
            reference_visits, candidate_visits,
            "seed {seed}: visited owner order"
        );
        let occupied = |engine: &EngineInner| {
            engine
                .world
                .entities
                .occupied()
                .map(|(id, _)| id)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            occupied(&reference),
            occupied(&candidate),
            "seed {seed}: final occupied ids"
        );
        assert_eq!(
            reference.world.next_original_creation_order,
            candidate.world.next_original_creation_order,
            "seed {seed}: creation counter"
        );
        assert_eq!(
            robin_util::state_hash::compute(&reference),
            robin_util::state_hash::compute(&candidate),
            "seed {seed}: replay state hash"
        );
    }
}

#[test]
fn owner_walk_scan_count_stays_linear_at_five_hundred_owners() {
    const OWNERS: usize = 500;
    let mut engine = EngineInner::new();
    engine.set_actors_frozen(true);
    for _ in 0..OWNERS {
        engine.add_test_entity(default_fx());
    }
    let assets = engine.test_runtime_assets();
    let reference_sim = crate::sim_rng::test_context();
    let candidate_sim = crate::sim_rng::test_context();

    let mut reference = engine.clone();
    let (retain_calls, reference_visits) = capture_ordered_gameplay_entities(|| {
        reference.tick_actor_owner_envelopes_reference_with_owner_hook(
            TickCtx::new(&reference_sim, &assets),
            |_, _| {},
        )
    });
    let (_, candidate_visits) = capture_ordered_gameplay_entities(|| {
        engine.tick_actor_owner_envelopes(TickCtx::new(&candidate_sim, &assets))
    });

    assert_eq!(candidate_visits, reference_visits);
    assert_eq!(candidate_visits.len(), OWNERS);
    assert!(
        retain_calls >= OWNERS * OWNERS / 2,
        "the old walk did only {retain_calls} retain calls"
    );
    let index = &engine.world.original_creation_order_by_entity;
    let scan_steps = index.scan_steps();
    let entries = index.entry_len();
    assert_eq!(entries, OWNERS);
    assert!(
        scan_steps <= entries as u64,
        "the walk examined {scan_steps} positions for {entries} entries"
    );
}

#[test]
fn owner_walk_reuses_its_order_buffer_between_ticks() {
    let sim = crate::sim_rng::test_context();
    let mut engine = EngineInner::new();
    engine.set_actors_frozen(true);
    for _ in 0..8 {
        engine.add_test_entity(default_fx());
    }
    let assets = engine.test_runtime_assets();

    engine.tick_actor_owner_envelopes(TickCtx::new(&sim, &assets));
    let capacity = engine
        .world
        .original_creation_order_by_entity
        .entries_capacity();
    let length = engine.world.original_creation_order_by_entity.entry_len();
    engine.tick_actor_owner_envelopes(TickCtx::new(&sim, &assets));
    assert_eq!(
        engine
            .world
            .original_creation_order_by_entity
            .entries_capacity(),
        capacity,
        "the second walk must not reallocate its order buffer"
    );
    assert_eq!(
        engine.world.original_creation_order_by_entity.entry_len(),
        length
    );
}

#[test]
fn owner_walk_skips_successor_shifted_by_current_owner_removal() {
    let sim = crate::sim_rng::test_context();
    let mut engine = EngineInner::new();
    engine.set_actors_frozen(true);
    let a = engine.add_test_entity(default_fx());
    let b = engine.add_test_entity(default_fx());
    let c = engine.add_test_entity(default_fx());
    let assets = engine.test_runtime_assets();

    let mut visits = Vec::new();
    engine.tick_actor_owner_envelopes_with_test_owner_hook(
        TickCtx::new(&sim, &assets),
        |engine, owner| {
            visits.push(owner);
            if owner == a {
                engine.remove_entity(a);
            }
        },
    );
    assert_eq!(visits, vec![a, c]);
    assert!(engine.get_entity(b).is_some());
}

#[test]
fn owner_walk_visits_reserved_creation_order_before_its_synchronous_children() {
    let sim = crate::sim_rng::test_context();
    let mut engine = EngineInner::new();
    engine.set_actors_frozen(true);
    let owner = engine.add_test_entity(default_fx());
    let assets = engine.test_runtime_assets();

    let mut visits = Vec::new();
    let mut published = None;
    engine.tick_actor_owner_envelopes_with_test_owner_hook(
        TickCtx::new(&sim, &assets),
        |engine, id| {
            visits.push(id);
            if id == owner {
                let order = engine.world.reserve_next_original_creation_order();
                let child = engine.add_test_entity(default_fx());
                let parent = engine.add_entity_with_reserved_creation_order(default_fx(), order);
                published = Some((parent, child));
            }
        },
    );
    let (parent, child) = published.expect("the owner hook published the reserved parent");
    assert_eq!(visits, vec![owner, parent, child]);
}
