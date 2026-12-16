# Multiplayer release-readiness campaign ledger

Start: 2026-12-10. Branch/worktree: `mp-release-readiness` (`.worktrees/mp-release-readiness`).
Scope: 2–5 player co-op campaign multiplayer, native host + native/browser clients.
Out of scope: ranked multiplayer, dedicated server, split-screen.

## Release gates ("finished and ready" = all pass on one frozen commit)

1. Zero unrecovered desyncs across the soak corpus; any hash mismatch auto-recovers
   via host snapshot, and host replays re-verify to the same hashes at EOF.
2. ≥60 full-mission soak completions + ≥200 fault injections; 100% host-replay EOF verification.
3. 100% no-fault joins reach BeginSim ≤30s; forced disconnects reclaim seat/selection/quick-groups ≤60s.
4. Tick p99 ≤20ms at max players (5p) under controlled bench conditions.
5. Zero panics/unbounded waits reachable from peer-controlled input (fuzz/adversarial corpus).
6. Every ledger item dispositioned with evidence; zero undispositioned items.
7. Full `docs/TESTING.md` quality matrix green on the frozen RC commit; tree clean.

## Baseline correction (verified by coordinator)

Local `main` (`1c4b8c8dd`, 2026-11-15) is **951 commits behind `fork/main`**
(`f4cf13414`, 2026-12-09, 0.10.0) and 0 ahead. The campaign integration branch was
initially created from local `main`; it will be reset to `fork/main` once the
read-only discovery audits against the current tree finish, and every finding
will be re-verified against `fork/main` code before any fix is attempted.
Main checkout has unrelated uncommitted work — untouched by this campaign.

## Machine / disk (2026-12-10)

- 12 cores, 15.8GB RAM (~7.9GB available), NVMe 354GB.
- Disk was 92% full (31G free). Reclaimed: stale worktree `target/` dirs
  (v10-nonlethal 38G + release-0.9.0 16G) and regenerable caches
  (`~/.cache` nix/esphome/web-agent/mozilla/go-build, uv prune, pnpm store prune),
  plus user-requested `Recordings/meetings` (4.7G). Now ~94G free (73%).
- Policy: builds serialized (≤6 cores), never during measurements; new worktree
  `target/` per AGENTS.md (never `CARGO_TARGET_DIR`); watch disk between profiles.

## Discovery subagents (14 launched, read-only)

Completed:
- **Diagnostics + fork-branch triage** — most Oct-06..19 audit items already fixed
  in `fork/main` (ancestry-verified subjects); remaining open items are mostly
  missing-content/external. Of the fork fix branches, issue-60/61/62, fps-63,
  map-bg-bounds, release-gate-030, replay-schema-source, ui-visual, build-workflow
  and unbounded-waits audit are **superseded by landings in `fork/main` — do not
  merge**. Genuinely unlanded: `repro/fail-restart` tip script (cherry-pick only),
  `research/multiplayer-harness` and `research/transition-barriers` docs (stale-check first).
- **MP TODO/test inventory** — 20 TODOs in MP scope: 0 blocking, 18 non-blocking,
  2 unclear (duplicate cached BeginSim on reconnect; recording while rewound).
  Test coverage is broad in-process; gaps: no Rust protocol-mismatch handshake test,
  no Spellforge adoption fault/budget test, no long fault/reorder soak, browser
  transport has no Rust tests (relay E2E manual only), doc drift (protocol 53/schema 66
  in prose vs 67/71 in code on this tree — recheck on `fork/main`).
- **Perf bench + soak design** — existing bench is 3p idle-input only, median/p95/max
  (no p99, hash excluded, per-frame `eprintln!` in timed loop, parity≠release profile).
  Published numbers: p95 0.37–2.03ms (3p idle). Cheapest fault injection is at the
  in-process `Link` channel layer (QUIC hides UDP reorder/dup); production-process
  soak via `multiplayer_live.py` generalized to 5p. No datadirs in checkout;
  candidate data root `Games/robin-hood`.

Pending (results to be appended and re-verified against `fork/main`):
peer-input invariant audit; reconnect/seat lifecycle; matchmaking/invite security;
snapshot/campaign transitions; determinism core; replay journals/verifier;
Spellforge snapshot adoption; modal lifecycle; wasm/browser transport;
build/release/CI audit; tick hotspot code audit.

## Next steps

1. Collect remaining audits; reset integration branch to `fork/main`.
2. Re-verify every P0 claim against `fork/main`; enter confirmed items above as ledger issues.
3. Baseline + threshold freeze (tick bench extensions: 5p, p99, animated input, no in-loop logging).
4. Build fault/soak harness (in-process Link generalization first), then fix workers
   in separate worktrees on disjoint subsystems, coordinator-integrated.

## Audit completions after initial ledger (coordinator-verified against fork/main)

- **Build/release/CI audit** (on stale tree) reported P0s: production wasm built
  without `multiplayer` feature (ticketSchema 0 stub), stale
  `wasm-www/runtime-contract.json` (23 vs code 24), and no PR gates for the
  production wasm/windows/android/release combos. **Coordinator verification
  against `fork/main` `f4cf13414`: the first two are FIXED there** —
  `RUNTIME_FEATURES = ["audio", "multiplayer"]` in `build-runtime.mjs` (with a
  comment naming exactly this failure), `runtime-contract.json` now matches code
  (datadir 24, net 78, replay 82, ticket 4), and `fork/main` CI gained
  `wasm-release`, `multiplayer-e2e`, `parity-cross`, `lint`, `docs` suites plus
  real `--release` builds in `native-release.yml`. Remaining audit items
  (publish gating, server toolchain pin drift, verifier-in-release.sh,
  builder provenance, doc freeze drift) must be re-checked on `fork/main`
  during integration before being treated as live issues.
- Lesson recorded: **no finding from a stale-tree audit is actionable until
  re-verified on `fork/main`.** Expect a large fraction of the remaining
  audits' P0s to disposition as already-fixed.
- **Spellforge snapshot audit**: no verified P0. Two P1s **confirmed still
  present on `fork/main`** by coordinator inspection (same constants/mechanisms):
  (P1-1) instruction budget is a Lua count-hook that `pcall` can catch and reset —
  `while true do pcall(function() while true do end end) end` freezes a peer in
  snapshot-adoption replay with no wall-clock timeout anywhere in
  `robin_spellforge`; fix = non-catchable budget error in the rilua patch.
  (P1-2) 16MiB memory limit bypassed by pre-allocation before checks
  (`string.rep` `Vec::with_capacity(total)`, `string.format` padding,
  `table.concat`) → host OOM abort on one peer only (split/crash divergence);
  fix = pre-check output size vs alloc limit in those stdlib functions.
  P1-3 (needs runtime confirmation): Lua name bindings are peer-local, no names
  digest in snapshot identity; frame-0 hash-equal fast path can skip adoption
  while peers hold different heaps — mitigated on the distributed-mod path by
  full-mod SHA, open on the local-copy join path. P2s: snapshot budget ignores
  `tape.failure` bytes; attach mutates assets before adoption validation;
  package SHA recomputed on every tape commit; residual `gcinfo`/`print`/
  `newproxy` nondeterminism surface; poison-recovery latent (panic = peer crash
  today); adoption replay unbounded with no progress timeout.
  Clean-checked: budget/hash recomputation before hashing/attach, journal
  digest derived-not-trusted, deterministic table/float formatting, no
  wall-clock in VM, yield boundaries fail gracefully on all peers.
- **Matchmaking/invite security audit**: no RCE/memory-safety findings; the
  serious issues are session-integrity/availability. **Coordinator-verified
  still live on `fork/main`**: (P1-1) native `Hello` with `browser_auth: None`
  is granted a seat-owning identity with no ticket/lobby check
  (`native/server.rs:1648-1650` on `fork/main`) — anyone who learns the public
  host endpoint id (gossip `Announce`, readable rhmp3 payload) can claim seats;
  `browser_join_enabled` gates ticket issuance but is not stored/enforced in
  admission. (P1-2) gossip `Announce`/`Start` unauthenticated; menu-side checks
  pin connect/mission/content but NOT `coop`/`expected_players`/`start_at`
  sanity (a forged `Start` can force/hang launch with wrong player count).
  (P1-3) gossip `Join`/`Leave` spoofable (sender discarded); host bakes the
  spoofable count into authoritative `expected_players`. (P1-4) BEP-44 DHT
  rendezvous slot poisonable (no seq window check on read; possible durable
  eclipse — needs mainline-semantics confirmation). (P1-5) unbounded pre-seat
  connections/admissions: content admission runs before seat claim with
  30-min decision/transfer timeouts, no semaphore/per-endpoint cap → host
  task/RAM/bandwidth exhaustion by Sybil endpoints. (P1-6) parked seats have
  no disconnected TTL (`fork/main` has `evict_unready_seats` only for the
  readiness barrier — recheck scope) → permanent seat squatting.
  P2s include: unbounded listing table/clone churn, uncapped DHT bootstrap,
  client content-possession unverified (`resume_offset` lie), resume-prefix
  poisoning, `continued_session` waiving mission check for fresh identities,
  TS shell rejecting 5-player tickets (`>4` vs Rust 5), ticket leakage via
  `?connect=` query path and INFO logs, `$USER` nickname fallback.
  Clean-checked: rhmp3 canonical/signature validation (Rust+TS), relay
  substitution resistance, seat-proof domain binding + expiry/redemption
  server authority, signer isolation, browser matchmaking fail-closed,
  content-transfer bounds (130MiB cap, pre-allocation length checks, final
  hash before mount). Campaign decision needed: is open direct-connect
  (anyone with endpoint id) intended, or invite-only? That decides P1-1 severity.
- **Reconnect/seat lifecycle + modal lifecycle + peer-input invariant audits**
  (stale tree; coordinator spot-verified on `fork/main`):
  - Reconnect D1 (duplicate cached BeginSim, fresh epochs → fatal on mid-mission
    reconnect), D2 (no barrier deadlines), D3 (ephemeral native client key burns
    seat on process restart) all **appear fixed/redesigned on `fork/main`**:
    single `NetMsg::BeginSim` send site fed from the cached `begun` tuple,
    `READY_BUDGET_MS = 120_000` with `ReadyDecision::Expired` eviction +
    `forced_frame`, and `client_transport_key()` derived from the durable
    install seed ("a process restart reclaims the same authenticated owner").
    Integration must still add the missing mid-mission reconnect regression
    test (existing tests are frame-0 only) to prove D1 stays fixed.
  - Modal P0 (all-ack barrier wedges forever on a dead peer) — stale-tree
    verified. `fork/main` comments indicate a quorum redesign ("roster …
    never who a page waits for"), disposition **re-trace required**: confirm
    a permanently-disconnected seat cannot block a story decision there.
    Modal P1s to recheck: host-fail strands modal clients in reconnect loop,
    filtered/unrenderable items orphaning active occurrences, HTTP/headless
    hosts bypassing all-ack entirely, Restart/Load bypass.
  - Invariant-audit new P0s (stale-tree verified; `fork/main` clamp status
    unconfirmed, each has a cheap targeted test — carry as high-priority
    re-verification items): peer `ReadyToSim{u32::MAX}` poisoning the barrier
    release frame; one bogus-session `ModalProposal` fatally killing the host
    mission instead of dropping that peer; unbounded host clock fields
    (`start_epoch_ms`, StateHash `clock_frame`/`ms_until_next_frame`) freezing
    or spinning clients; far-future `origin_frame` inputs and hash frames
    accumulating unbounded (`fork/main` `peer_hashes.retain` pruning exists —
    verify bounds); commit-path `panic!` on closed detached writer (fork/main
    shows `writer_closed` typed errors in places — recheck remaining panics);
    nested bitcode length prefixes bounded only by outer frame size
    (needs fuzz/alloc-limit confirmation).
  - Reconnect P1s to recheck on `fork/main`: re-Prepare fatal after
    ack-then-disconnect (D4), browser reconnect unbounded/host-restart loop
    (D5), lost Commit wedge, non-atomic snapshot adoption vs in-flight
    BroadcastInput (D8), modal quorum over dead seats (D10, see modal above),
    half-open transport deadlines (D11).
- **Snapshot/campaign-transition audit**: stale-tree P0-1 (duplicate Prepare
  on reconnect fatally rejected by client, then host barrier wedges) and
  P0-2 (transition `awaiting` built from current writers only, excluding
  pre-disconnected roster seats; no timeout/abort) **appear addressed on
  `fork/main`**: `PendingSnapshotTransition` carries `deadline_ms` with
  `ExpiredTransition` eviction, payload budget helper exists, and client
  Prepare refusal is now a logged `TransitionAborted` observability event
  with `Result` propagation instead of a fatal invariant. Integration must
  prove with tests: disconnect between Prepare and Commit → re-Prepare
  idempotent re-ack; deadline expiry → eviction/abort path taken on all peers.
  P1s to recheck on `fork/main`: (P1-3) Save transitions ack before
  profile/history validation (CampaignExit validates pre-ack, Save does not);
  (P1-4) client terminal Restart queues a local LoadRestart that always fails
  in MP (spurious error dialog, possible next-mission leakage); (P1-5) host
  Quit preserves continuation, suppressing the host-left fatal so clients
  reconnect forever. P2s: commit-delivery panics (see invariant audit),
  relay pinning captured once with no fallback, `validate_link` outside the
  replay-restore fallback, deferred-exit asserts after consuming pending exit.
- **Wasm/browser transport audit**: P0-1 (production wasm without `multiplayer`)
  already dispositioned fixed on `fork/main` above. Coordinator-verified live
  on `fork/main`: TS shell still rejects 5-player tickets (`> 4` at
  `join_ticket.ts:181` vs Rust max 5); browser `handshake_frame: None` still
  unbounded (though `reconnect_attempt` now has a timeout on `fork/main` —
  partially fixed). Needs-confirmation P1: the documented "browser peer replay
  refusal" has **no traceable enforcement** — `init_recording` creates a
  recorder for browser MP clients too (no MP gate found on stale tree or
  `fork/main` spot-check; only the rollback checker is MP-gated); if true, a
  browser peer publishes a competing replay and writes IndexedDB every frame.
  P1 privacy: full rhmp3 ticket logged on the browser path and mirrored into
  auto-uploaded diagnostics (panic within 30-min window exfiltrates a live
  invite; combines with the native-seat-claim bypass). P1: 128MiB snapshot
  decode runs synchronously on the browser main thread (triple allocation,
  unbounded bitcode decode vs native's I/O thread) — stall/OOM magnitude
  needs runtime confirmation. Broken `live-relay-e2e.mjs` waits dispositioned
  superseded: script deleted on `fork/main`, replaced by the `multiplayer-e2e`
  suite (verify relay-loss coverage there). No server unit test constructs
  `BrowserPeerAuth`/`authenticate_peer` — seat-proof path untested at unit level.
  Clean-checked: directional pre-allocation limits, seat-proof/signer typing
  and isolation, ticket canonicality both sides, COOP/COEP production headers,
  replay-admission worker bounds, fail-closed disabled builds.
- **Replay journals/verifier audit**: no P0. P1-1: spool 16MiB single-line cap
  silently kills recording and can fail mission init — headers containing
  Spellforge packages (JSON ~4× expansion, ≳4MiB package), network-snapshot
  JSONL lines, and save-continuation mirror prefixes each exceed the cap by
  construction; mirror preflight runs before the primary write, so a spool
  cap kills the primary too. Fix: chunk-commit lines, decouple mirror failure
  from primary. P2s: host below-horizon late inputs dropped with no
  boundary/taint (reachability doubtful today); `validate_link` failure
  hard-invalidates recording instead of embedded fallback; `peer_hashes`/
  `pending_inputs` unbounded (same as invariant audit); ranked
  setting-mutation commands untainted client-side (verifier rejects — safe
  direction, eligibility misstated); BeginSim-only rewrites may record
  mislabeled boundaries; JSONL local lane has unbounded frame lines and
  duplicate metadata last-wins; browser seek-sidecar `stage()` re-decodes
  without worker proof (shell ordering mitigates); "host-only recording" is
  documentation, not a gate (no seat/role check in `init_recording`, no clap
  conflict for `--record` vs `--connect`); playback periodic-hash mismatches
  advisory-only. Clean-checked: boundary recording on standard paths,
  misclassification resistance (kind flips stay tainted), co-op ranked
  policy both directions, verifier admission, compact admission canonicality,
  Spellforge journal digest recomputation. P3: rolled-back hash intervals are
  a one-interval desync blind spot.
- **Tick-hotspot audit**: P0-1 host bitcode-encodes a full engine snapshot
  **every tick under the `initial_snapshot` Mutex** (joiners need only a recent
  snapshot; encode also stalls the handshake thread; `publish_initial_snapshot`
  encodes twice). **Confirmed still per-frame on `fork/main`**
  (`frame_simulate.rs:1660`). P0-2 full authoritative `Engine` clone every
  frame for dense rollback checkpoints (50 retained uncompressed; ~50× state
  resident; plus `Arc::make_mut` fast-grid fork per script session).
  P0-3 owner walk O(N²): `original_slots.retain(...)` after every slot over
  append-only entity slots that grow with every projectile/coin ever spawned.
  **Retain loop confirmed still present on `fork/main`** (`tick.rs:1986`).
  P0-4 3D LOS scans every sight obstacle (grid path is a passthrough; the
  grid-culled path serves only legacy 2D queries). P0-2/P0-4 mechanisms need
  fork/main re-trace during integration; architecture spot-checks unchanged.
  P1s: presentation clone per tick on graphical peers (second full clone),
  display-order recompute per tick just for arrow refresh, redundant
  static-area hashing per instance + discarded hashes in rollback replay,
  anti-collision scanning all slots per moving actor, detection redundancies
  (listener-invariant sound scans ×5, per-entry viewer queries), achievements
  doing 4 scans + BTree churn every tick, titbit sync linear searches,
  fog-of-war (opt-in, wasm serial), pathfinding 1 completion/frame cap with
  synchronous A* spikes and full-graph reset per search, unbounded rollback
  reconstruction within one frame (lag amplification). Bench cross-ref: the
  stock bench excludes snapshot encode, checkpoint cloning, presentation,
  hashing, and rollback — it is a floor, not the MP frame cost. Fix order:
  lazy/on-demand snapshot encode (P0-1) → owner-walk registry (P0-3) →
  LOS grid culling (P0-4) → checkpoint CoW/sparse (P0-2, highest risk to
  rollback exactness, validate by hash comparisons).
- **Determinism-core audit**: P0 (mechanism verified, divergence
  needs-runtime-confirmation): tick code calls libm transcendentals
  (`sin/cos/tan/acos` in movement, formation, bow, fog; `geo` boolean ops)
  across Cranelift-dev, LLVM-release, wasm-musl/libm, and mingw targets —
  1-ulp differences are routine and there is **no cross-target hash-equality
  gate** (wasm gate is compile-only). **Confirmed: the same call sites exist
  on `fork/main`** (`movement.rs:2206-2207`, `movement_step.rs:470`).
  Fix/test: portable deterministic transcendentals in `robin_util`, or restrict
  MP to matched targets until a native↔wasm↔windows replay-hash gate passes.
  P1-1: gameplay `LevelAssets` (profile manager, speech catalog/durations,
  mission program bytecode, sprite scripts) are **neither hashed nor compared
  at handshake** — only grid lengths + script-name existence are preflighted;
  the frame-0 hash-equal fast path can skip adoption while peers keep divergent
  local assets forever (generalizes the Spellforge names gap). Fix: assets
  digest exchanged in Hello/Welcome on all transports (exists today only for
  browser/distributed-mod content identity). P1-2: true-headless driver never
  queues a live sound boundary (graphical flow does post-tick) → pending
  speech never resolves → deterministic divergence within frames of the first
  exclamation, then snapshot-adopt loop; `fork/main` headless reconstructs
  sound boundaries only under `replay_upgrade_capture`, live path still
  suspect — re-trace + twin test (headless vs graphical hashes per frame), or
  refuse headless+MP at launch. P1-3: same-drain `Input` then `InitialSnapshot`
  — stale `late_inputs` survive adoption (only `Disconnected` clears them) →
  spurious reconnect loops. P2s: console/Ezekiel local mutations never
  broadcast in MP; nested-selection adjacency inference lacks per-seat sequence
  numbers (rests on single-stream FIFO); hash masking hides −0.0/NaN-sign and
  HashMap iteration-order divergence (clean today, fragile tomorrow).
  Clean-checked: input ordering at all three sort points, transactional
  splice/reconstruction, RNG single-stream + seed serialization, speech
  timing locale-independence, skipped-field audit, no wall-clock in tick.
- **Discovery phase complete (14/14 audits).** Branch rebased onto
  `fork/main` (`f4cf13414`) with ledger commits replayed cleanly. Next:
  (1) re-verify each ledger P0/P1 against `fork/main` code with targeted
  tests/reads, (2) baseline tick measurement with extended bench,
  (3) fault/soak harness, (4) fix workers in separate worktrees.
- **Re-verification (on `fork/main` tree) — perf cluster: ALL LIVE.**
  (1) Snapshot encode every host tick under the `initial_snapshot` Mutex,
  no lazy encoding (`multiplayer.rs:45,989-994`; called per advancing tick
  `frame_simulate.rs:1657-1661`, headless `headless.rs:482-486`;
  `publish_initial_snapshot` double-encodes). (2) Dense rollback = full
  `Engine` clone every frame, 50 retained `Live` checkpoints, no CoW/sparse
  for dense tier. (3) Owner walk O(N²) `retain` after every slot
  (`tick.rs:1986`), `sort_by_key` without cached keys, spawn full-rescan.
  (4) 3D LOS unculled (`sight_obstacle.rs:1341-1377`;
  `FastFindGrid::is_reachable_3d` passthrough at `fast_find_grid.rs:3409`).
  (5) Presentation full clone per tick when interpolation enabled.
  (6) Bench unchanged: 3p idle, 180 frames, median/p95/max, in-loop
  `eprintln!`, no assert (`story_regression.rs:1050` on this tree).
  Bench extension plan (dispatched to worker branch `mp-bench5p`):
  5 PCs with `pc_ids().len()==5` assert, 2500 frames/mission, warmup 25,
  animated `GroupMove` orders every 25f per seat, in-loop logging removed,
  p50/p95/p99/p99.9 JSON line (`ROBIN_TICK_BENCH_JSON:`) + assert
  wall p99/p99.9 ≤20ms, TESTING.md command switched to `--release` with
  `ROBINHOOD_DATA_DIR=/home/admin/Games/robin-hood/game`.
- **Re-verification — Spellforge/replay cluster: 5 LIVE, 2 PARTIAL, 0 FIXED.**
  (1) Budget pcall-escape LIVE (count-hook reset before fire, plain catchable
  Runtime error, no cumulative counter, no wall-clock anywhere in
  `robin_spellforge`). (2) Memory pre-allocation LIVE (`check_alloc_limit`
  zero callers; `string.rep`/`format`/`table.concat` allocate up to GiB
  before any check). (3) Names/frame-0/attach PARTIAL (tape hash covers
  package sha indirectly; names still peer-local; attach mutates assets
  before adoption validation). (4) Residual nondeterminism LIVE
  (`gcinfo`/`print`/`newproxy` reachable, `tostring(table)` arena-index based).
  (5) Replay spool 16MiB line cap LIVE (Spellforge header / network-snapshot
  line / continuation prefix exceed by construction; mirror preflight before
  primary write couples spool failure to primary). (6) Browser recorder gate
  LIVE as policy gap — no MP/browser gate in `init_recording` on either
  platform, and an existing test asserts every live peer records; campaign
  must decide: enforce host-only (gate + clap conflict) or correct the docs
  and pin the submission-side seat gate as the real boundary. (7) Bounds
  PARTIAL (`local_hashes` capped 256 fixed; `peer_hashes`/`pending_inputs`
  still unbounded; `validate_link` still outside fallback; JSONL frame lines
  unbounded, duplicate `h/sv/lb` last-wins).
- **Re-verification — barriers cluster**: (1) Duplicate BeginSim PARTIAL —
  exactly-one-per-connection now (mutually exclusive gates, 3 tests), but
  epoch still re-minted (`now+100`) at 2 of 3 send sites when
  snapshot_frame > begun_frame, and client `Running`+BeginSim still fatals
  (no tolerance arm). (2) Ready barrier FIXED for initial/resync/never-ready
  (120s budget + watchdog eviction + forced begin; caveat: bogus
  `ReadyToSim{u32::MAX}` unclamped — see peer-input cluster). (3) Snapshot
  transition PARTIAL — deadline/eviction/commit landed (60s + 1s/64KiB),
  expiry commits instead of aborting (no resume-old-mission outcome);
  `awaiting` still writers-only (pre-disconnected seat excluded, rejoins next
  mission; bounded, not wedged). (4) Re-Prepare PARTIAL — server
  duplicate-ack fixed; client still rejects a second Prepare on a live
  connection (recovery works only via Disconnected-abandons-Prepared).
  (5) Modal quorum PARTIAL — dead seats no longer block (mask = published
  sim seats, shrunk on release; frozen-but-connected bounded by 300s ack
  budget); HTTP-step bypass LIVE (gated, by-design test asserts it);
  host-fail during modal bounded but not modal-aware.
- **Re-verification — peer-input bounds: 0 FIXED, 5 LIVE, 3 PARTIAL.**
  LIVE: ReadyToSim frame unclamped into barrier max (intentional per comment,
  test encodes it); far-future origin/hash accumulation (server stamps
  `max(now,origin)+2` unclamped, client queues any target ≥ effective,
  `peer_hashes` uncapped); nested bitcode plain `decode` with only outer
  frame caps (contrast sprite admission's `decode_with_limit`);
  `current_epoch_ms()` expect-panic wrapper still called per-frame;
  Welcome seat not checked `< coop.players`, BroadcastInput unvalidated at
  decode. PARTIAL: bogus ModalProposal (wrong-session dropped per-peer;
  valid-session non-active shared instance still fatal to host + drains
  lose queued events); host clock fields (180s admission watchdog bounds
  far-future BeginSim to a freeze-then-fatal; StateHash schedule has no
  window — far-future clock_frame spins, far-future delay pauses forever);
  commit path still `panic!`s on closed writer queue (`server.rs:492-502`)
  while dispatch side is typed; required-broadcast aborts fan-out on first
  closed writer; ModalDecision/Prepare delivery failures `fail_server` the
  whole session instead of detaching one peer.
- **Re-verification — matchmaking cluster: gossip SIGNING landed**
  (`edec3454e`, pre-dates fork/main — ledger corrected): Announce/Start are
  signed and verified against `game.id` key before any state. Still LIVE:
  native Hello seat grant unconditional (item 1, product decision pending);
  `validate_started_game` does NOT pin expected_players/coop/start_at
  (existing test blesses expected 2→3 divergence — forged Start with valid
  signature fields intact can still mis-launch); Join/Leave unauthenticated
  (sender discarded; host bakes spoofable count into authoritative config);
  DHT read_slot no seq window, uncapped merge, re-bootstrap only at
  neighbors==0; pre-seat admissions unbounded (30-min decision timeout, no
  semaphore/per-endpoint cap); parked seats immortal post-BeginSim (TTL
  product decision; eviction covers ready-barrier only, seat numbers never
  recycled); listings/DHT-bootstrap caps absent (signature gate only);
  host-side content possession unverified (`resume_offset==len` lie);
  TS 5-player ticket rejection LIVE; host issuance still logs full ticket
  (browser client side FIXED — no ticket in diagnostics; `?connect=` query
  path LIVE).
- **Re-verification — determinism cluster**: (1) Libm transcendentals PARTIAL —
  no portable replacements, ~15 tick-reachable call sites inventoried;
  Linux↔Windows parity-cross gate exists (1 corpus case, provisioned-only);
  wasm↔native hash gate absent; actual 1-ulp divergence UNCONFIRMED
  (needs runtime replay comparison). (2) LevelAssets handshake identity LIVE
  (native local-copy path; frame-0 skip keeps divergent local assets).
  (3) Headless live sound boundary LIVE (only prod `queue_sound_boundary`
  callsite is graphical flow; headless reconstructs only under
  `replay_upgrade_capture`). (4) Same-drain stale `late_inputs` LIVE
  (adoption paths don't clear; Disconnected does). (5) Console/Ezekiel
  PARTIAL (WIN/LOSE broadcast fixed; sim cheats + DIES IRAE/Ezekiel still
  local-only ungated). (6) Per-seat seq LIVE-absent; adjacency inference
  unchanged (stable sorts mitigate; no splice test).
- **Bench baseline (worker `mp-bench5p`, cherry-picked `3edd44a54`)**:
  5 PCs asserted present (mission-authored PCs also tick — 9 total on H07;
  bench animates each seat's assigned PC), 2500 frames/mission, animated
  GroupMove orders, warmup 25. Release profile: worst wall p99 = 2.44ms
  (H07), p99.9 = 5.36ms (S01), all missions pass ≤20ms assert.
  Scope: engine tick only (excludes snapshot encode/clone/hash/render) —
  gate 4 not yet certifiable end-to-end until P0-1/P0-2 costs are included
  or separately budgeted.
- **Fix batch 1 integrated** (workers `mp-bench5p`, `mp-headless-sound`,
  `mp-lobby-pin`, `mp-peer-bounds`; cherry-picked `3edd44a54`, `9be379402`,
  `423be4300`, `4ebc95c1f`; coordinator clock-helper dedupe on top).
  Integrated tree verified by coordinator: `cargo test -p robin_rs --lib
  --features multiplayer multiplayer` = **220 passed, 0 failed, 6 ignored**.
  Landed: headless live sound boundary (+120-frame twin hash test, failed
  at frame 6 pre-fix), same-drain stale-input clearing (3 tests),
  started-game structural pinning (expected==coop.players ∈1..=5,
  CoopRules::validate, ±5min start window), TS 5-player ticket bound,
  host ticket redacted from tracing; ReadyToSim snapshot-frame clamp +
  non-sim exclusion, origin target clamped to now+delay+250, peer_hashes
  capped 256 + far-future drops, pre-epoch clock no longer panics in frame
  drivers, Welcome seat < coop.players decode check (players==1 legacy
  exemption), BroadcastInput player_id < MAX_PLAYERS at decode + coop
  window at admission. Known residuals from batch 1: StateHash schedule
  window unclamped (far-future clock_frame spin / delay pause), bogus
  ModalProposal still fatal host-side, commit-path panics remain,
  duplicate BeginSim in Running still fatal, re-Prepare on live connection
  still rejected — all dispatched in batch 2.
- **Campaign decisions (coordinator recommendations adopted 2026-12-11)**:
  (D-a) **Invite-only when links are published**: when a host publishes
  browser join links (`browser_join_enabled`), fresh seats require ticket
  auth (browser proof or native ticket presentation); known-owner reconnects
  unaffected. Direct-connect hosts that never publish links remain
  open-connect by explicit configuration (documented in UI/docs as such).
  (D-b) **Parked-seat TTL 15 minutes** post-disconnect (incl. across mission
  continuation), then seat number reusable by a new owner; generation guards
  already prevent stale-owner interference. Modal quorum already shrinks on
  disconnect, so TTL bounds roster exhaustion, not page waits.
  (D-c) **Host-only canonical recording enforced for browser peers**:
  browser MP clients do not record (no competing canonical replay, no
  per-frame IndexedDB writes); native diagnostic recording stays (documented
  boundary replays). Docs corrected to match; pin with a test.
  (D-d) All subagents on this campaign run model `meta/muse-ember-1.1`.
- **Decisions D-a/D-b/D-c implemented** (workers `mp-invite-ttl`
  `f22ad85bc`, `mp-browser-recorder` `f98b319b2`; integrated `6f57bc9d8`,
  `1de495187`, coordinator-verified: multiplayer suite 231 passed).
  D-a: `ServerContext.invite_required` derived from `browser_join_enabled`
  at the single construction site + inherited across campaign continuation;
  fresh bare native Hello rejected (typed) when required, known-owner
  reconnects unaffected; native ticket joins reuse `BrowserPeerAuth` (native
  Ed25519 transport key signs the existing seat-proof message — no new wire
  variant); `--join` CLI path wired end-to-end (real-iroh E2E test).
  FOLLOW-UP: native menu/matchmaking joins carry no ticket — menu needs a
  pasted-`rhmp3` affordance calling the ticket client, else menu joins to
  invite-required hosts get the typed rejection (by design, documented).
  D-b: parked seats timestamped, 15-min TTL swept on the 500ms barrier
  watchdog + lazily at admission, seat numbers reused lowest-free,
  generation guards intact, ages (not wall times) cross continuation.
  D-c: pure predicate `browser_recording_allowed` gates `init_recording`
  (wasm+MP+non-host → no recorder; spool generation still begun so
  `get-replay` returns the empty-recording error); wasm target check passed;
  docs corrected. One merge conflict resolved by coordinator
  (`server_protocol.rs` constants, `replay_init.rs` recorder block).
- **StateHash/BeginSim clock windows integrated** (`6c34ca3c2`→`19d6bd2b0`;
  coordinator-verified multiplayer 262 + timing 20 green):
  `accept_schedule` now bounds host clock samples at the single timing
  choke point — future frame ≤ local+25 (STATE_HASH_INTERVAL, the existing
  prediction horizon), delay ≤400ms (slow-motion frame, the provable
  honest maximum — the brief's suggested 80ms would have rejected honest
  slow-mo) — rejected samples warn and leave last-good schedule untouched.
  BeginSim start >30s in the future refused at admission (never clamped:
  local rewrite would split start frames); distant-past starts still
  admitted (cannot freeze; cached-begin replay legitimately carries them).
- **Lazy encode + presentation refresh integrated**
  (`95f6f4686`→`30e51a48d`, `96145cc1f`→`c6047407f`; coordinator-verified
  multiplayer 244, rollback 106, interactive 14 green):
  Snapshot encode: per-tick `mark_initial_snapshot_dirty` is one atomic
  store; encode happens on the game-loop thread only when a handshake
  requested it (counter-asserted: startup 1, +10 marks still 1, request → 2,
  re-request at same frame → still 2), always outside the slot mutex;
  `publish_initial_snapshot` encodes once and reuses bytes (was twice);
  handshake waits bounded 2s before the peers lock, paused frames service
  requests. Wire format unchanged. Presentation: working engine refreshed
  in place (`refresh_from_authoritative`, exhaustive per-domain
  `clone_from`, compiler-enforced completeness) instead of full clone per
  tick — counter-asserted 1 construction across sequential ticks +
  discontinuity; refreshed hash == fresh-clone hash == authoritative hash
  incl. after spatial sampling (behavioral identity proven, not assumed).
  Residual perf: dense 50-checkpoint full clones (P0-2) and per-tick
  `spatial_presentation_snapshot()` collect remain.
- **Menu ticket + DHT hardening + console gate integrated**
  (`5f5d3b01e`→`169577c45` with coordinator dedupe, `c19cb9c0d`→`d9942e75a`,
  `0dc255067`→`ec71e57af`; coordinator-verified menu 14, native_ticket 2,
  session_setup 4, rendezvous 6, matchmaking 14, console 30 green):
  Menu: native "Join with invite code" affordance (validate-before-dial,
  typed errors in status line, code tail only in UI); route helper prefers
  `--join`, else code-shaped connect; coordinator dedupe kept D-a's client
  API (`connect_client_in_campaign_with_ticket`, ticket last param) and
  resolved the dial-address gap in `session_setup` (code-as-address →
  ticket's signed relay endpoint via `dial_addr_for_ticket_route`) — the
  menu worker's duplicate client helpers/tests were dropped in favor of
  D-a's (real-iroh E2E retained). DHT: seq window ±300s around slot minute
  (i128 arithmetic), sorted strided sample capped at 64 ids (flood cannot
  crowd out by arrival order; not Sybil resistance, documented), announce
  write self-first + strided to 30, re-bootstrap every 4 ticks even with
  neighbors (pure `should_rebootstrap` decision fn). Console: sim-affecting
  commands (~35, incl. Ezekiel instakill) REFUSED in MP for host and client
  alike with a visible message (no replicated PlayerCommand exists per
  cheat; WIN/LOSE mission-end broadcast untouched; presentation-only kept
  local; SP byte-identical). Residual: HTTP console dispatch
  (`http_server/dispatch.rs:310-354`) has the same local-apply surface —
  one-line follow-up applying the same predicate, owned by whoever edits
  that file next.
- **Perf batch integrated** (workers `mp-owner-walk` `5e868a065`,
  `mp-los-cull` `2cc86d2af`; coordinator-verified tick 128 + vision 66 +
  geometry reachable_3d 8 green):
  Owner walk: per-slot O(N) retain → conditional retain only when a removal
  epoch moved during the slot (wasp self-kill and visited-owner kill cases
  pinned with pre-fix goldens — naive retain-drop would tick successors a
  frame early and break parity); `sort_by_cached_key`. Walk is now
  O(N + R·N) typical instead of O(N²) always. LOS: `is_reachable_3d` grid
  path culls statics by segment-bbox cell candidates (superset proof via
  `box_ground` registration), dynamics always tested, brute-force fallback
  for unloaded/off-grid/NaN cases; 720-comparison seeded equivalence vs
  brute force + cell-boundary edges. Remaining brute-force callsites
  outside the worker's allowed files (abilities, enemy util, input, wasp,
  melee evaluate/swordfight, detection/live_visibility/friend_check/
  owner_scheduling) are a follow-up reroute — signatures preserved.
- **Determinism design (read-only worker, `meta/muse-ember-1.1`)**:
  Item A (LevelAssets digest): 16 un-hashed runtime tables inventoried
  (profiles, speech catalog/durations, mission programs, script names,
  sprite caches, level grid — explicitly `#[state_hash(skip)]`, pathfinder
  graph, hiking/passage/water/material/ambience, entity prototypes).
  Recommended: canonical SHA-256 domain-separated digest reusing StateHash
  byte streams, computed once per mission at asset seal, carried on
  `InitialSnapshot` (NOT Hello — client hasn't loaded the mission;
  NOT Welcome — host advertises before load), gated in
  `on_initial_snapshot` before both the frame-0 hash-equal skip and
  mid-mission adoption. Steps: A1 digest fn + derives (no wire change,
  twin-asset tests), A2 wire + gate + `NET_PROTOCOL_VERSION 78→79` +
  runtime-contract, A3 `AssetsReject` UX (seat released host-side).
  Replay schema untouched by A alone. Risks: tick-time sprite-cache
  insertions vs seal-time hash; browser-vs-loose sprite representation
  false-rejects (must exercise via Item B gate before A2 ships).
  Item B (float determinism): ~15 tick-reachable transcendental sites +
  load-time `hypot` sites inventoried. Recommended: promote already-locked
  `libm 0.2.16` to a direct `robin_util::det_math` wrapper
  (`force-soft-floats`, zero new crates), swap all tick + load-time sites;
  hand-rolled polynomials rejected. Gate-first: Tier-1 synthetic
  wasm↔native hash-chain test in hosted CI (fixtures exist), Tier-2 extend
  `parity-cross` to 3 legs (linux/windows-wine/wasm) with bow/fog/formation/
  drunk corpus cases. Migration: transcendentals swap changes results vs
  current builds ⇒ single coordinated window: NET 79 (shared with A2,
  bump once) + REPLAY_SCHEMA 82→83, parity corpus re-recorded, `to_bits`
  goldens re-pinned. Order: B1 gate evidence → B2 swap → A1 digest →
  combined A2+B3 release window. Actual 1-ulp divergence today remains
  UNCONFIRMED until B1 runs.
- **A1 + LOS reroute integrated** (`dea05409b`, `9361e27b3`, `bbb2ac9cc`;
  coordinator-verified level_assets 14, sight 16, vision 66, melee 245,
  detection 143 green; pushed to fork):
  A1: `LevelAssets::assets_digest(spellforge_package_sha256)` — 30-section
  canonical SHA-256 (domain `robinhood/level-assets/v1`), StateHash streams
  via private capture hasher, 9 exact derives added, ONE bitcode fallback
  (`scripts.names`, outside derive scope), prototype maps manually sorted
  (ObjectType not Ord) incl. sprite attachments beyond StateHash projection
  (deliberate, flagged for A2), PathGraph static payload fed explicitly
  (derive emits only a skip marker for StaticArc — the trap is test-pinned),
  golden digest pinned. No wire change.
  LOS reroute: 10 remaining prod callsites moved to the grid method
  (input bow, wasp, melee evaluate/swordfight, detection ×2,
  live_visibility, friend_check, owner_scheduling, ai/mod civilian panic);
  2 left brute-force with reasons (`abilities::can_carry_on_shoulders` and
  `ai_enemy::detects_360` carry no grid — signature changes out of scope);
  fixture walls registered in grid in 2 test files (one was already broken
  by the first LOS commit on the integrated tree).
- **Spellforge budget escapes fixed** (worker `mp-spellforge-budget`
  `85727b2dc`→`ed19c67ae`; coordinator-verified robin_spellforge 31+2+1+1
  and engine spellforge 3 green): cumulative Rust-side instruction counter
  + fatal `LuaError::InstructionBudgetExceeded` re-raised through
  pcall/xpcall/coroutine-resume (genuine guest errors still catchable);
  allocation pre-checks in `string.rep`/`format`/`table.concat`/`..`/
  `unpack`/`gsub` + post-Rust-closure `gc_check`; `gcinfo`/`print`/
  `newproxy` stripped (tostring(arena) deliberately unpinned — justified).
  `vendor/rilua.patch` regenerated and byte-verified against pristine
  0.1.24 both directions; VM ABI digest deliberately moved
  (`87c3b138…`→`540d1989…`, pin updated with comment — old-ABI packages
  remain inadmissible). NOTE: the first run of this worker stalled ~11h
  with uncommitted diff; resumed via follow-up and completed cleanly.
- **Barrier/modal/save/http/join-leave wave integrated**
  (`229b7f42b`→`ca98d9897`, `b261892f4`→`7303b8e43`, `676f1410f`→`9d51d9b8e`,
  `379d142d6`→`8bfa03fc4`, `f5c455cbe`→`8d9a182c1`; coordinator-verified
  multiplayer **261 passed**, modal 22, terminal/http/matchmaking/menu/
  console suites green):
  Barrier: duplicate BeginSim in Running is a no-op in the frame-aware
  drain path (future-frame still errors; legacy strict `apply` unchanged);
  duplicate Prepare (same id + exact payload) re-acks on a live connection,
  different payload/id still refused by name.
  Modal/commit: bogus shared-story ModalProposal dropped+warned per-peer
  (host session survives; genuine fatals preserved but now fail AFTER
  requeueing retained/other drained events); commit fan-out no longer
  panics on closed writers (skip+detach, remaining peers still commit);
  required broadcasts continue past closed writers, detaching only those
  seats (Prepare fan-out likewise). Residual: `modal_net.rs:218` still
  panics on genuine service Err — follow-up in that file.
  HTTP console: same predicate at the HTTP dispatch layer (after
  mission-end diversion), existing NotImplemented refusal shape.
  Join/Leave: signed with the ephemeral gossip endpoint key, signer must
  equal claimed peer_id (which already was the key's public half);
  unsigned/legacy refused at decode AND roster (hard-reject mirrors
  Announce rollout; serde layer still decodes legacy payloads); listings
  capped 256 with deterministic expired-first/oldest eviction + receipt
  validation; roster count re-validated at Start (never clamped-and-baked).
  Save transitions: pre-ack validation (history schema, catalog restore
  against cloned ProfileManager, descriptor resolution incl. archive
  existence-by-hash on native; wasm descriptor-shape only, async noted);
  client Restart awaits host snapshot (no doomed local LoadRestart);
  host Quit no longer preserves continuation (clients get host-left Fatal;
  committed transitions unaffected). Coordinator fix: two identity tests
  took ENV_LOCK guards (env-mutating tests raced their derivations —
  flake surfaced only after integration).
- **Barrier idempotency + modal/commit scoping integrated**
  (`229b7f42b`→`ca98d9897`, `b261892f4`→`7303b8e43`; coordinator-verified
  multiplayer 261 + modal 22 + modal_session_ 3 green):
  Duplicate BeginSim in Running is a no-op in the frame-aware drain path
  (frame ≤ cursor; future-frame still errors at every layer; legacy strict
  `apply()` unchanged, tolerance lives in the drain used by both drivers).
  Duplicate Prepare with same id + exact payload re-acks on a live
  connection (parked wire payload retained; different payload/id still
  refused by name). Bogus peer ModalProposal dropped+warned at the engine
  session layer (host survives; disconnect-the-seat deliberately NOT done —
  only signal is full-resync ReconnectForSnapshot, which would loop on
  legitimate retransmits); drain requeues retained/other on EVERY exit
  path incl. genuine fatals. Commit fan-out: no panics on closed writers
  (skip+detach, remaining peers + host still commit exactly once; host
  channel closed is the only fatal). Required broadcasts continue past
  closed writers detaching only those seats; Err only if ALL live peers
  failed. Residual: `modal_net.rs` still panics on genuine service Err
  (dispatched as follow-up worker mp-modal-net-fix).
- **Modal-net panic/orphan fix integrated** (`955600374`→`f9372952e`;
  coordinator-verified engine modal 23, client modal 67, multiplayer 262):
  all five `modal_net` panic sites + `modal_state` batch-path expects now
  log and enqueue a deduped `NetEvent::Fatal` through the existing
  transport-fatal mission drain (no silent wedge, no process panic);
  filtered/unrenderable story items (empty dialogue, popup/debriefing/
  Sherwood without resources, resources vanishing mid-batch) auto-complete
  exactly once via new `auto_complete_unrenderable_modal` (client proposes
  Completed, host decides/discards per presented state, strict-replay
  shape preserved). Residual: legacy blocking `show_*` adapters'
  `present_modal` expects remain (distinct path, not batch/take_ready).
- **B1 determinism gate integrated** (`132ee48e5`→`e9f40f26d`;
  coordinator-verified native 5 + parity_check 28 + lifecycle_gate 22):
  synthetic Tier-1 scenarios (group-move formation, melee push strike,
  bow acos elevation, drunk vision cone, fog circles) pin 25-frame hash
  chains on native AND wasm. **Worker ran the wasm leg locally in headless
  Chrome: all five chains bit-identical native↔wasm — no live divergence
  today, B2 det_math swap is precautionary, not urgent.** Suite wiring:
  browser-audio gate now also builds/runs the robin_engine wasm test
  module requiring all five cases (no workflow change needed). Unproven
  remains: Windows MSVC libm (Tier-2 parity-cross), tan constants,
  sim_timeline ln, out-of-exercised-range inputs.
- **Tier-0 soak harness integrated** (`367475ab5`→`b268936d1`;
  coordinator-verified soak 4 in 19.6s + modal_session_ 3 green):
  seeded fault-injecting Link over the full NetEvent surface (legacy modal
  path preserved verbatim when fault mode off), QUIC-faithful lane model
  (control/modal delay+dup FIFO; gameplay delay/reorder + loss-as-reconnect;
  advisory droppable), 20 seeds × 600 frames with modal + disconnect
  injection per run — **zero anomalies**: hash equality at every settled
  25-frame boundary, modal exactly-once, seats/selection preserved.
  Two divergences during development were harness-fixture artifacts
  (asymmetric pending-input queues; frame-133 start leaving host journal
  unseeded — soak starts at frame 0 like production hosts), fixed in-harness
  and documented. GroupMove omitted (synthetic level has no sectors).
  This is gate infrastructure, not the ≥60-mission/≥200-fault release
  corpus — Tier-1 (iroh proxy) and Tier-2 (production processes) remain.
- **B2 det_math integrated locally, push HELD for version window**
  (`64fc2862b`→`b1de25440`; coordinator-verified util 39, determinism_gate
  5, geometry 327 green): `libm 0.2.16` promoted to direct dep of
  `robin_util` with `force-soft-floats` (verified to win feature
  unification; transcendental polynomials contain no fma), wrapped as
  `robin_util::det_math` (f32/f64 sin/cos/sin_cos/tan/acos/atan/hypot/ln).
  All tick + load-time sites swapped (~30 sites across engine/geometry/
  level_data incl. load-time hypot in compiled_elevation/stair paths);
  presentation-only robin_rs sites untouched. **Zero golden/re-pin changes
  and all five determinism chains unchanged**: exercised inputs are
  bit-identical libm-vs-glibc or 1-ulp diffs washed out by f32 casts /
  i16/u16 quantization before hashed state (broad sweeps confirm libm is
  genuinely active and differs in general). B1 gate is therefore a weak
  ULP detector — equality now holds by construction (same pure-Rust libm
  source all targets). NO version constants touched by design: NET 79 +
  REPLAY 83 bump lands at integration with A2 in ONE commit; integration
  branch intentionally not pushed between B2 and that bump.
- **A2 assets-wire integrated locally, push held with B2**
  (`bad0db627`→`dd72506e0` + coordinator soak-harness fix;
  coordinator-verified multiplayer 270 + soak 4 green):
  `assets_digest` rides `InitialSnapshot` (NetMsg/NetOutbound/NetEvent —
  the exact wire audit for the bump), sealed once at bootstrap
  (`MissionBootstrap::into_runtime`, sole production constructor; flow
  post-init seal is cached no-op), slot sibling on NetChannels, server
  opening stamps it (refuses opening if snapshot present but unsealed),
  client gate in `on_initial_snapshot` BEFORE frame-0 skip and mid-mission
  adopt, local digest parameterized by the decoded snapshot's tape package
  SHA. Mismatch → `AssetsDigestMismatch` fatal with short-hex player text
  (no reconnect loop). AssetsReject wire path deliberately skipped
  (refusal tears down transport; seat releases via existing plumbing).
  CampaignExit carries no digest by design (next mission re-gates).
  Coordinator fix: Tier-0 soak harness patterns/initializers now forward
  and supply the digest (synthetic peers digest their local assets).
- **Connect-scrub + legacy modal expects integrated locally**
  (`9ce430e4d`→`e82b61a03`, `3e69d71e6`→`8b0552917`; coordinator-verified
  menu 15, modal 70 green; integration push still held for bump window):
  `?connect=` query ticket path REMOVED (producer search: zero code
  constructs such URLs; fragment is the only produced channel) and TS
  capture now scrubs before validating (malformed codes can't linger;
  stray connect params stripped on boot). Legacy blocking `show_*`
  adapters no longer panic on presentation failure: shared
  `present_legacy_modal` helper logs + queues deduped fatal + retires the
  occurrence + completes locally; ModalDismissalGate repeat-request assert
  converted to logged-ignore (audit found it unreachable, kept defensive).
  Residual (dispatched): mid-block service errors inside legacy
  `show_dialogue`/`show_popup_scroll` loops queue the fatal but those
  loops never pump the mission drain — can still spin on poll==None.
- **Mid-block modal residual fixed** (`d5cf884ea`→`71965a1a1`; verified
  modal 70 + queued_fatal 3 + dialogue 14 + popup 7): new
  `ModalNet::has_queued_fatal` peek (no existing peek existed); dialogue
  outer loop checks after each dismissal poll, tail loop extracted to
  `await_dialogue_dismissal` checking after each poll, popup `run_modal`
  checks via `queued_fatal_exit` before each tick. All exit promptly into
  the mission drain; SP inert (no transport → never fatal). Residuals:
  gate PUBLISH errors still retry in-block by design; transport-thread
  fatals land on the incoming mpsc (unpeekable) — only deduped modal
  fatals exit blocks.
- **Version window closed: NET 79 + REPLAY 83** (coordinator bump commit
  `6bb701bd4` after integrating det_math `b1de25440`, assets-wire
  `dd72506e0`, possession `a4a2f9af4`→`871f4eb21`, admission caps
  `fc130b834`→`0b69bc2a7`, dense-measure `dcf5cace4`→`db29f7128`;
  coordinator-verified multiplayer **288 passed**):
  NET 79 = assets digest on InitialSnapshot + possession proof fields
  (ContentOffer nonce, ContentReady/Prepared proof). REPLAY 83 = det_math
  transcendentals. Ranked mirrors alias run_types constants (single
  source); runtime-contract regenerated canonically (79/83, ticket 4
  unchanged, datadir 24 unchanged); MULTIPLAYER.md freeze prose corrected
  (66→83). Admission caps: semaphore permits max(expected+2,4) acquired
  pre-Hello, one in-flight per endpoint, decision timeout 30min→120s
  (consent dialog can legitimately idle >30s; transfer budget stays
  30min), wasm client decision timeout mirrored to 120s by coordinator.
  Possession: two-level domain-separated SHA256 (digest over full
  canonical package — prefix-only proof at offset 0 would be trivially
  forgeable — then proof over digest+nonce; reconnect O(1) from stored
  digest); nonce per offer, zero-nonce offers rejected handshake-side.
  Dense measurement (release, contended laptop): live pipeline
  clone+tick+hash p50 ≈2.21ms worst mission (H07), retained encoded
  proxy 18.9MiB worst (50×~397KB), compressed would be −80% bytes at
  2.9–5.8× capture CPU, clone is 61–76% of tick — sparse+replay widening
  ranked first IF optimizing (needs correction-frequency data). No
  production change from measurement. Tier-1 soak found one real bug,
  pinned ignored: `ReconnectRequired` reason races conn.close
  (diagnostic loss only; recovery unaffected) — fix is drain-before-close
  follow-up.
- **ReconnectRequired close-race fixed** (`e59963222`→`490612f1f`;
  coordinator-verified soak 12 incl. un-ignored repro ×3, multiplayer 290):
  writer tracks terminal-frame (Commit/ReconnectRequired) completion;
  after the peer loop ends, server finishes the stream and awaits the
  peer's own close bounded by the 2s commit-drain budget before
  `conn.close` — peer-close is the only delivery proof iroh offers
  (buffered-notify only proves buffering, hence stronger than a literal
  commit-drain copy). Seat release order unchanged; never-closing peers
  released at deadline (new unit test); recovery semantics untouched.
- **Spellforge residuals integrated** (`1d3f24c24`→`ed8c06025`;
  coordinator-verified script_types 23, spellforge 31+2+1+1, rs spellforge
  32 green): `tape.failure` bytes now counted in the 32MiB combined
  snapshot budget incl. the no-package branch, and `fail()` caps records
  at source (message ≤64KiB, traceback ≤20000 frames = VM MAXCALLS,
  strings ≤4KiB, total ≤1MiB — honest records are 1-frame/empty vectors
  rendered into the message, far below caps). Runtime attach is now
  staged: construct → adopt against trial clone → install only on success
  (guest entry() still runs at stage time, documented); CampaignExit
  asymmetry fixed by the same restructure (valid packages no longer
  rejected for a locally-missing runtime). ABI digest moved again by
  design (`540d1989…`→`11760fb5…`, pin updated with comment).
- **Quality-matrix baseline + coordinator fixes**: matrix worker ran the
  runnable suites at `c265699a3`: format/core/assets/protocols/parity/
  client (2768 nextest)/tools/wasm-dev/tooling PASS; engine FAIL (rng
  inventory drift: Tier-1 soak's seeded RNG unregistered) and services
  FAIL (bwrap missing on this host) — both fixed by coordinator:
  inventory entry added (test-only seeded fault RNG, counts asserted),
  `pkgs.bubblewrap` added to the repo devShell (flake.nix), verifier
  tests resolve bwrap/prlimit/true/sleep/false via PATH instead of
  hardcoded /usr/bin (NixOS has no FHS paths; CI Ubuntu unaffected), and
  the hand-rolled sandbox probe gates on /usr/lib64/ld-linux presence
  (skips with reason on NixOS, still exercised on Ubuntu CI). Unused
  `current_epoch_ms` import in game_session/mod.rs removed (would have
  failed the un-run lint gate). Coordinator-verified: rng_inventory ok,
  services suite fully green. Still BLOCKED/unrun at baseline: lint,
  client-release, wasm-release, multiplayer-e2e, fixtures-*, gpu*,
  browser-audio, editor-browser, native-lifecycle, parity-cross
  (disk stopped at 11G free mid-run; matrix worker target alone was 46G).
- **Replay frame-0 nickname hash fix integrated** (`001b8b1ed`→`7327f1fe9`;
  coordinator-verified engine replay 92 + client replay 146 green):
  root cause was NOT snapshot timing — host seat 0's process-local nickname
  (`--mp-nickname host` in Tier-2) was hashed into SeatState but stored
  nowhere in the replay, so playback with any other nickname could never
  match frame 0. Fix: manual `StateHash` for SeatState hashes nickname as
  the empty label (nicknames are documented presentation-only; ranked
  verifier already connects HOST with empty nickname). Empty-nickname
  hashes are bit-identical to before (existing corpus/SP chains unaffected);
  connected/selection divergence still hashes differently. Tier-2 evidence
  replays recorded with non-empty nicknames remain unplayable cross-process
  (their hashes embed the nickname) — new recordings always play.
  Correction to matrix entry above: the `current_epoch_ms` import in
  game_session/mod.rs is USED by pre_tick test modules via glob imports;
  coordinator's removal broke tests and was reverted (warning is
  cfg-dependent upstream behavior, not a migration leftover).
- **Headless-window + snapshot-generation fixes integrated**
  (`41d268bd2`+`5816cb8da`→`2decba891`+`c8b66ecfe`,
  `e5971f781`→`9251ad6e6`; coordinator-verified timing 21, headless 16,
  multiplayer 294, engine multiplayer 60, soak 12):
  Headless deadlock (Tier-2 blocker 1): resync-only was falsified live
  (134 resyncs/60s, input starved) — shipped both: headless MP HOST now
  paces at realtime 40ms (single-player/replay headless still free-run;
  --fast-forward still overrides) + resync latch (3 consecutive far-future
  rejections → exactly one ReconnectForSnapshot per recovery, single bogus
  sample pends nothing). Tier-2 headless 2p rerun by worker passes
  end-to-end in 7.2s with zero rejections.
  Snapshot identity: root cause was frame-only identity — bootstrap
  publishes pre-PostInitialize frame-0 bytes, graphical flow's
  PostInitialize tail re-encoded post-hook state at the same frame 0, and
  seats ≥2 were served the replacement. Canonical frame-0 is the
  bootstrap state (host recording hash = seat-1 snapshot; post-hook is a
  separate replayed paused frame). Fix: mutation generation in
  InitialSnapshotSignal (same-frame mutations require re-encode;
  eager set/publish bump generation), flow tail uses
  `set_initial_snapshot_if_frame_changed`, server wait revalidates against
  the exact cloned pair. Worker Tier-2 3p rerun proves identical frame-0
  adoption — BUT exposes the next defect: peer2 never receives
  `ConnectSeat(seat1)` (broadcast only reached peers connected at
  generation time; seat-1 connect stamped frame 3 predates peer2's join),
  desyncing at frame 25 (recovered). Dispatched as mp-connect-replay.
- **ConnectSeat replay integrated + Tier-2 5p PASS**
  (`265715a45`→`859ae3909`; coordinator-verified multiplayer 296 + soak 12):
  `publish_connect_seats` records every publication; a late joiner's
  opening queue replays prior seats' connects directed-only with ORIGINAL
  stamps after modals and before BeginSim, guarded by snapshot floor
  (inclusive — subsumed connects would loop below-horizon), latest-per-seat,
  own-connect skip iff live-republished, and transition suppression.
  No wire change. **Coordinator Tier-2 rerun (5p graphical, 300s soak,
  fixed binary): completed=true, no_desync_reported=true, desync_count=0,
  1186 hash-OK lines frames 0–7875, freeze probes all 5 peers, seat
  preservation 1–4, peer4 kill→fresh-identity relaunch refused cleanly
  with host alive + survivor hashes reconciled. Host replay plays to EOF
  clean (7885 frames, no desync lines) under the nickname fix.**
- **Release mechanics fixed** (`aced7c873`→`6e2e7bf0a`; coordinator-verified
  `test_release.sh` green): native publish now gated on a `quality-gate`
  job requiring a successful rust-quality run at the exact SHA (polls, or
  dispatches once on the tag; fail-closed) + rust-quality gained a `v[0-9]*`
  tag trigger; server release image tag derives from `rust-toolchain.toml`
  channel + Dockerfile hash (stale reuse impossible, toolchain ARG passed
  explicitly, musl target added); `release.sh` builds the verifier
  (`--with-verifier`, static musl at HEAD), asserts SOURCE_COMMIT==HEAD,
  and atomically repoints `authority` before deploy (dry-run prints all);
  wasm staging stamps builder provenance (rustc/bindgen/wasm-opt/wasm-strip
  versions actually used) into manifest.json with additive corpus-verifier
  acceptance; TESTING.md freeze numbers corrected (datadir 24/mission 15).
  MULTIPLAYER.md needed no change (already constant-referencing).
- **Warden v2 integrated + lint/fixtures-demo green** (`e28a5af4f` +
  coordinator fixes; coordinator-verified full `lint` clippy
  workspace `-D warnings` PASS and full `fixtures-demo` 14/14 PASS):
  corpus worker's modal warden (answer outstanding story `PopupText`
  during waits/soak, throttled, mirrors browser driver) cherry-picked
  onto integration. Lint fixes: `current_epoch_ms` import moved into
  `pre_tick::tests` (the parent glob chain still resolves it in test
  builds, shipped build no longer sees the unused import — supersedes
  the earlier revert note), test-only helpers annotated
  `#[cfg(test)]` (`attach_snapshot_spellforge_runtime`,
  `PeerSessions::owner_seats`), `io::Error::other`, matchmaking refresh
  via `get_mut`. Fixture fix: `original_demo_dialogue_portraits` uses
  the shared `original_data::data_file` resolver instead of a
  hardcoded uppercase `DATA/` (demo ships `Data/`).
- **Tier-2 corpus results (integration binary; evidence in
  /tmp/opencode/tier2-corpus-*)**: graphical zero-desync PASS H07/H01/
  S01 2p (71/109/106 hash-OK), demo 5p, H01 5p; headless 2p bonus
  PASS; **H36 campaign-transition completed with `verdict: observed`,
  failures `[]`** (evidence `tier2-corpus-H36-campaign`, warden v2).
  New production bugs found and NOT yet fixed: (a) H07 2p replay
  strict-EOF panic `invalid replay terminal: "replay terminal
  LevelFailed must match exactly one recorded campaign update, got []"`
  (`headless.rs:369` / `session_policy.rs:174`) — recorder emitted no
  campaign update for the live LevelFailed; (b) H07 5p and S01 5p
  (×2) deterministic recovered frame-175 desync on seats 2–4 after
  late-input rollback spanning the paused host window (local
  `4d37694c8cec6e9c`/`71d7a68f34b8d2b3` vs host
  `e72069b489db0a4f`/`a1d3e7036402c318`; all peers share wrong hash,
  `recent-timeline-history` earliest 134→target 151 replayed 17).
  H07-5p r2 summary: completed=false, desync_count=10, hash_ok=529,
  soak window 349→375, host stayed alive through Lose debrief.
- **Matrix-rest partial reruns**: `client-release` PASS (2968 passed,
  30 skipped); `lint` PASS; `fixtures-demo` PASS; `multiplayer-e2e`
  invalid first run (wrong demo data root with full-game H01), to rerun
  with full-game root + release binary. Unverified: wasm-release,
  browser-audio, fixtures-fullgame/legacy, native-lifecycle, gpu*,
  editor-browser, parity-cross, replay-83 parity corpus re-record.
