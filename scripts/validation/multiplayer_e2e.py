#!/usr/bin/env python3
"""Gated process-layer multiplayer end-to-end suite (issue #6).

The contract is `docs/multiplayer/HARNESS.md`: section 2 owns the scenario
schema, the fault vocabulary and each row's `proves` binding, section 5 owns this
layer's execution site, evidence layout and exit contract, section 6 owns the
bootstrap. Section 1's corpus table is the coverage floor and names which rows
this layer proves.

This is section 2's process layer: real `robin` binaries, real signals, real
per-install state, driven and asserted over loopback HTTP. The corpus is loaded
through `scenario_corpus` (one schema, one expansion) and only the rows whose
`proves.layer` is `process` run here — a `log` or `exit` assertion is what makes
a row one. Every other scenario is listed in `summary.json` with the layer its
`proves` names, so nothing is dropped silently.

Exit status (section 5):

  0  every `expect` of every selected scenario was observed
  1  an assertion failed, or a selected row was refused because this layer
     cannot express its faults. A refusal is a harness gap, not a clean run:
     the row is listed under `refused` in `summary.json` and keeps the suite red
     while section 1 still claims that cell
  2  the deadline was hit: a scenario budget, a barrier wait bounded by the
     transition-watchdog deadline plus a margin, or a settle window that covers
     the transport's idle timeout and the client's reconnect budget. Exit 2
     means a promised state was missed, never that the machine was slow
  3  a prerequisite is missing, the corpus or its contract cannot be read, and
     nothing about the game was proved

Nothing is installed and nothing is skipped.

  ROBINHOOD_DATA_DIR=/path/to/full-game \\
    python3 scripts/validation/multiplayer_e2e.py \\
      --binary target/debug/robin --data "$ROBINHOOD_DATA_DIR" \\
      --snapshot "$(git rev-parse HEAD)" --evidence /tmp/mp-e2e

The runner confines itself to a loopback-only user/network namespace with
`unshare --user --map-root-user --net` and starts its own Xvfb inside it, so a
run never shares a display or a network with another session.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import functools
import json
import multiprocessing
import os
from pathlib import Path
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import traceback
import urllib.error
import urllib.request

import input_worker
import scenario_corpus
from lifecycle_gate import require_python_xlib
from runtime_evidence import (
    DriverInterrupted,
    digest,
    finish_children,
    snapshot_client,
    stop_process_group,
    verify_client,
)
import supervised

ROOT = Path(__file__).resolve().parents[2]
CORPUS = ROOT / "scripts/validation/scenarios"
OVERLAY = ROOT / "assets/core-datadir"
ANSI = re.compile(r"\x1b\[[0-9;]*m")

# Section 5: "a barrier wait is bounded by the transition-watchdog deadline (#4)
# plus a margin". The deadline is the snapshot barrier's commit budget — 60 s
# plus one second per 64 KiB of payload (.../multiplayer/native/server_protocol.rs
# TRANSITION_COMMIT_MS and TRANSITION_PAYLOAD_BYTES_PER_SECOND). These scenarios
# carry no payload near that, so the fixed part plus a margin bounds the wait.
TRANSITION_WATCHDOG_S = 60
WATCHDOG_MARGIN_S = 30
BARRIER_DEADLINE_S = TRANSITION_WATCHDOG_S + WATCHDOG_MARGIN_S
# A committed choice is admitted from `/command` before the engine echoes it on
# a later frame. Bound the HQ readback that proves the deployment posts were
# issued against a still-live map-selection screen, far below the barrier's
# commit budget: a refusal must name the choice, not spend a whole deadline.
DEPLOYMENT_READBACK_S = 10
# Replicated `SelectPc` commands are stamped for
# `max(now, origin) + INPUT_DELAY_FRAMES` and applied in the pre-tick
# drain at exactly that frame; `/host-debug` drains post-tick, so the
# earliest truthful `selected` readback is snapshot frame >
# post_frame + INPUT_DELAY_FRAMES (robin_engine::multiplayer). The HQ
# proof poll waits for that window — and for admission to open, since
# pre-BeginSim posts are deferred and flushed at gate-open — before it
# may call a select unheld. Mirrored here because the harness cannot
# import the engine constant; keep the values identical.
INPUT_DELAY_FRAMES = 2
# The frame-aware proof poll is bounded far below the barrier budget:
# the application window is a handful of frames once the gate opens, so
# a select still unheld when this deadline expires is a genuine engine
# reject, named loudly before deploying. The deadline is the only
# reject verdict: opening the window is merely the earliest truthful
# readback, and an apply can land after it (case-H40-f89d7b012044), so
# the poll keeps running — re-posting once partway — until it expires.
HQ_SELECTION_PROOF_WINDOW_S = 30
# A run settles once no peer has advanced a frame or its admission phase for
# this long: longer than INITIAL_CONNECT_TIMEOUT (15 s,
# crates/robin_rs/src/multiplayer/client_session.rs), so a peer that is silently
# retrying its first handshake has spent its budget and said so before the
# driver calls the session settled. Log growth is not a progress signal: a
# reconnecting peer writes a schedule line per second forever.
QUIET_S = 25
# After the last injected fault, every row is read one initial-handshake budget
# later: the killed or refused peer has had its full chance to report, and a
# negative promise ("the host released no BeginSim") is only worth reading after
# the reaction it denies has had time to happen. A reaction later than that
# belongs to a different fault, not to this one.
SETTLE_S = 20
# A peer whose session dropped keeps retrying for the client's reconnect budget
# (.../multiplayer/client_session.rs RECONNECT_BUDGET) before it publishes the
# fatal that ends the process, and each attempt may be asleep for the capped
# backoff (MAX_RECONNECT_BACKOFF) when the budget runs out. The drop itself is
# only noticed when the transport's idle timeout expires: noq's default
# `max_idle_timeout` is 30 s (noq-proto TransportConfig::default), which iroh
# keeps. Section 1's bounded reconnect is observable only after that whole
# window, so the settle deadline covers it.
TRANSPORT_IDLE_S = 30
RECONNECT_BUDGET_S = 60
RECONNECT_BACKOFF_MAX_S = 10
SESSION_DEADLINE_S = max(BARRIER_DEADLINE_S,
                         TRANSPORT_IDLE_S + RECONNECT_BUDGET_S
                         + RECONNECT_BACKOFF_MAX_S + WATCHDOG_MARGIN_S)
# A running session that has not advanced a frame for this long is holding a
# story scroll: the driver presses Return on the real window again.
SURFACE_RETRY_S = 4
MAX_DISMISSALS = 8
# Bounded story-popup dismissals on the campaign HQ map, where a mission entry
# can leave a synchronized PopupText holding frame 0 until every seat
# acknowledges it. Once the budget is spent, a further Return would be plain
# map input and the row stops dismissing; the map is not to be peppered.
HQ_DISMISSAL_BUDGET = 4
DEFAULT_BUDGET_S = 600
# Every supervised child runs in a transient unit whose RuntimeMaxSec is a
# backstop for a dead driver, never the way a scenario ends. It therefore sits
# one margin above the row's own budget: a shorter child budget (the display's
# old fixed 1800 s against H39's 3600 s) ends a healthy row early.
SUPERVISION_MARGIN_S = 30
BOOT_S = 120


def row_budget_s(expanded):
    """The scenario's own budget, the one the driver's alarm enforces."""
    return int(expanded.get("budget_s", DEFAULT_BUDGET_S))


def supervised_budget_s(expanded):
    """The backstop TTL for a unit started on this scenario's behalf."""
    return row_budget_s(expanded) + SUPERVISION_MARGIN_S

# The host publishes the game's Sherwood index on `/state.campaign`; every walk
# decision reads that key. This constant is only the fallback for a legacy state
# that lacks the key (an older binary in an operator's evidence directory), not
# an authority for the current campaign's mission order.
CAMPAIGN_HQ_KEY = "sherwood_mission_idx"
HQ_MISSION_INDEX = 0
# Only these externally tagged ModalKind variants are debriefing pages the walk
# may answer with a typed DialogResult. A terminal notice or a mission-state
# confirmation is not a debriefing and answering it would be refused.
DEBRIEFING_KINDS = frozenset({"Debriefing", "FinalDebriefing"})
# The full-run row's result policy. Lost missions and the either-seat terminal
# matrix belong to their own rows; this walk advances every mission it enters.
CAMPAIGN_WALK_RESULT = "won"
DIALOG_RESULTS = {"won": "Completed", "lost": "Restart"}
# A guard against a walk that loops on the same decision forever.
MAX_WALK_ACTIONS = 256
# Published state fields that say the session cannot continue. Budget expiry
# and silence are bounded by the driver's deadlines, not by a `/state` field.
CAMPAIGN_ERROR_FLAGS = ("error", "session_failed", "session_error", "fatal")
# A guest that publishes campaign facts has written its own copy of the
# campaign. The driver records that in the guest's log so the H40 row's
# `log(absent=guest campaign slot write,count=0)` is a real observation rather
# than a needle no surface can ever print.
GUEST_SLOT_WRITE_NEEDLE = "guest campaign slot write"

# H41's two-session claim is a named proxy. The process layer has no save-load
# endpoint and the native launcher has no boot auto-resume, so the row proves a
# real process boundary, one host slot and roster, no guest slot writes, and a
# non-regressing published mission index. Raw save bytes remain CP03's claim.
TWO_SESSION_PROXY = (
    "two-session-resume proxy: two real process runs on the same host slot and "
    "roster with no guest slot and a non-regressing published mission index; "
    "the process API has no save-load endpoint, so no save bytes are read"
)
# H42-H45: the bound on every terminal press's settle. A modal press that
# closes no page cannot prove a terminal action; the row reads this bound, not
# the process exit code (the review's stated failure mode). The action vocabulary
# itself belongs to the corpus, which validates it before this runner loads it.
TERMINAL_SETTLE_BUDGET_S = 30

# Section 2: the layer this suite is, named by each row's `proves`.
PROCESS_LAYER = "process"

# Section 2's process column, and the verbs it cannot express from a scenario
# file: `truncate` is marked unsupported there, while `diverge` ("POST /native
# on that peer alone") and `stall-surface` ("same") need a native op or a
# surface deadline the fault schema does not carry. The `netem` verbs are the
# fourth: the table names `netem` for them, but this runner applies faults with
# signals and relaunches only, so selection refuses them by name instead of
# letting `apply` read a harness gap as a game failure.
PROCESS_FAULTS = frozenset({"kill", "stop", "continue", "restart", "rejoin", "session-cut",
                            "mission-result", "script-win", "console", "command", "native", "key"})
NETEM_FAULTS = frozenset({"duplicate", "drop", "reorder", "delay"})
NETEM_GAP = ("section 2 names `netem {verb}` for the process layer and this suite has no "
             "netem driver, so the row is a harness gap")
UNEXPRESSIBLE_FAULTS = {
    "diverge": "section 2's process meaning is `POST /native` on that peer alone, and a "
               "fault names no native op or arguments to post",
    "truncate": "section 2 marks `truncate` unsupported at the process layer",
    "stall-surface": "a fault names no surface or deadline for the process layer to hold",
}

# Admission phases `/state` reports (.../game_session/runtime/admission.rs
# wire_name). Section 1 names barriers while `/state` names phases, so this is
# the one mapping between them; `modal-ack` has no phase or field at all and is
# therefore unprovable here. A barrier is *reached* when the peer is at it and
# *released* when it is past it, so `running` is never a reached content or
# snapshot barrier — it means the peer has moved on.
#
# The two admission phases are transient: a joining peer's snapshot and
# `BeginSim` arrive in the same handful of frames, so a 100 ms sample can miss
# both (a run watched `peer_waiting_for_snapshot` → `waiting_for_start` with no
# sample between, and a row that anchored a fault on `content-ready` waited out
# its whole deadline). A fault may therefore be scheduled only on a fact that
# persists — a frame counter, a set `begin_sim_frame`, a seat — and a pre-ack
# drop is proved at transport, where it is applied in process.
CLIENT_PHASE_ORDER = (
    "peer_waiting_for_snapshot",
    "peer_waiting_for_begin",
    "waiting_for_start",
    "running",
)
CLIENT_CONTENT_PHASE = "peer_waiting_for_snapshot"
CLIENT_SNAPSHOT_PHASE = "peer_waiting_for_begin"
RUNNING_PHASES = frozenset({"running"})
POSITIVE_ASSERTIONS = frozenset({"exit", "barrier", "final-operation", "mission",
                                  "hash-equal", "hash-chain", "presentation", "campaign",
                                  "campaign-choice", "campaign-rejoin", "campaign-resume",
                                  "terminal-matrix"})
# `exit` states a peer is gone: zero or nonzero. `running` states it is still
# there, which is how a row says "the host survived this fault" — `/state`
# evidence alone cannot, because the samples stop when the process does.
# `hash-equal` is positive because it only holds once a cadence was observed at
# all; a row whose whole promise is "the peers agree and the session keeps
# running" would otherwise wait out the deadline instead of settling when the
# agreement it names has been watched.
EXIT_RUNNING = "running"

# Section 5 evidence per run. `binary.sha256` is repeated inside each run so a
# single scenario directory is a complete record on its own.
EVIDENCE_FILES = ("scenario.json", "summary.json", "events.jsonl", "hashes.json",
                  "binary.sha256")


class PrerequisiteMissing(RuntimeError):
    """Section 6: nothing about the game was proved (exit 3)."""


class ScenarioDeadline(RuntimeError):
    """Section 5: a promised state was missed inside its budget (exit 2)."""


class Unprovable(RuntimeError):
    """A selected expectation has no process-layer observation (exit 1)."""


# ── Contract reading and selection (pure) ────────────────────────────────


def contract_faults(scenarios, identifier):
    return [
        fault
        for step in scenario_corpus.chain(identifier, scenarios)
        for fault in scenarios[step][1].get("faults", [])
    ]


def unexpressible(faults):
    """Why the process layer cannot express these faults, or `None`."""
    for fault in faults:
        verb = fault["fault"]
        if verb in PROCESS_FAULTS:
            continue
        if verb in NETEM_FAULTS:
            return NETEM_GAP.format(verb=verb)
        if verb in UNEXPRESSIBLE_FAULTS:
            return UNEXPRESSIBLE_FAULTS[verb]
        return f"unknown fault verb `{verb}`"
    return None


def proves_layer(scenarios, identifier):
    """The layer the row's `proves` names (the corpus gate has checked it)."""
    try:
        return scenarios[identifier][1]["proves"]["layer"]
    except (KeyError, TypeError) as error:
        raise scenario_corpus.ContractError(
            f"{scenarios[identifier][0]}: no `proves` binding, so nothing proves it"
        ) from error


def select(scenarios):
    """Split the corpus by the binding its own row declares (section 2).

    Returns `(run, skipped, refused)`. Both non-running lists carry the reason, so
    a scenario is never dropped silently. A refused row is a harness gap: it is
    proved by this suite, which cannot express it, and section 1 still claims the
    cell, so it keeps the suite red until one side changes.
    """
    run, skipped, refused = [], [], []
    for identifier in sorted(scenarios):
        layer = proves_layer(scenarios, identifier)
        if layer != PROCESS_LAYER:
            skipped.append({
                "id": identifier,
                "prover": layer,
                "reason": (
                    f"section 1 binds {identifier} to {layer!r} and its `proves` names the "
                    "Rust test that executes it; this suite runs only process rows"
                ),
            })
            continue
        reason = unexpressible(contract_faults(scenarios, identifier))
        if reason is None:
            run.append(identifier)
        else:
            refused.append({"id": identifier, "kind": "harness-gap", "reason": reason})
    return run, skipped, refused


def exit_code(verdicts):
    """Section 5: 0 only when every selected scenario observed its expectations."""
    return 0 if verdicts and all(verdict == "observed" for verdict in verdicts.values()) else 1


def suite_verdict(prerequisites_missing, interrupted, hangs, refused, verdicts):
    """The suite's one verdict, worst first.

    A refused row never ran, but section 1 still claims its cell with this suite
    as the prover, so a refusal is a harness gap and is never a clean run.
    """
    if prerequisites_missing:
        return "prerequisite-missing"
    if interrupted:
        return "interrupted"
    if hangs:
        return "hang"
    if refused:
        return "harness-gap"
    return "observed" if exit_code(verdicts) == 0 and verdicts else "failed"


SUITE_EXIT = {"prerequisite-missing": 3, "interrupted": 2, "hang": 2}


def suite_exit_code(verdict):
    """Section 5's exit contract, from the verdict alone."""
    return SUITE_EXIT.get(verdict, 0 if verdict == "observed" else 1)


# ── Campaign walk (pure decision) ────────────────────────────────────────


def undisclosed_completed_rose(before, after):
    """Whether the completed count proves a resolution happened.

    The proof is the pair, taken in order, never either sample alone: a
    strict increase the driver itself observed between the pre-conversion
    baseline and the readback sample. An undisclosed baseline (`None`, or
    a non-int) proves nothing and fails closed, as does a non-int
    readback; a well-typed pair proves a rise only when it strictly
    increases.
    """
    if not isinstance(before, int) or isinstance(before, bool):
        return False
    if not isinstance(after, int) or isinstance(after, bool):
        return False
    return after > before


def campaign_hq_index(facts):
    """The Sherwood index the game published, with a legacy-state fallback.

    A current `/state.campaign` always carries `sherwood_mission_idx`, sourced
    from `Campaign::get_sherwood_mission_idx()`. Only a state from an older
    binary falls back to the historical index zero.
    """
    if isinstance(facts, dict):
        value = facts.get(CAMPAIGN_HQ_KEY)
        if isinstance(value, int) and not isinstance(value, bool) and value >= 0:
            return value
    return HQ_MISSION_INDEX


def presentation_kind_name(presentation):
    """The `ModalKind` variant of a `/state.presentation`, or `None`.

    serde serialises the enum externally tagged: `{"Debriefing": {"text_id":
    …}}`. A bare string is accepted only for legacy evidence.
    """
    kind = presentation.get("kind") if isinstance(presentation, dict) else None
    if isinstance(kind, str) and kind:
        return kind
    if isinstance(kind, dict) and len(kind) == 1:
        name = next(iter(kind))
        if isinstance(name, str) and name:
            return name
    return None


def campaign_walk_step(state, planned_result):
    """One decision from the host's published facts and the planned result.

    The game decides *which* mission is next: this function only reads
    `campaign.complete`, `campaign.awaiting_choice`, `campaign.suggested_choice`
    and the visible terminal page, and commits exactly the suggestion. It never
    computes mission order, and it never falls back to an accessible mission the
    game did not suggest. A peer's `campaign` is `null` (Task 3), which is an
    error here: only the host may author a walk step.

    Returns one of `end_mission`, `answer_page`, `choose_next`, `done`, `error`
    with the fields the driver needs to issue one HTTP request. Error states
    include desync, a published session failure/fatal, and a missing or invalid
    suggested choice; budget expiry and silence are bounded by the driver's
    waits, not by a `/state` field.
    """
    def error(reason):
        return {"action": "error", "reason": reason}

    if not isinstance(state, dict):
        return error("no state sample from the host")
    multiplayer = state.get("multiplayer")
    if isinstance(multiplayer, dict) and multiplayer.get("desync_count", 0):
        return error(f"desync_count={multiplayer['desync_count']}")
    for flag in CAMPAIGN_ERROR_FLAGS:
        if state.get(flag):
            return error(f"{flag}={state[flag]!r}")
        if isinstance(multiplayer, dict) and multiplayer.get(flag):
            return error(f"multiplayer.{flag}={multiplayer[flag]!r}")

    campaign = state.get("campaign")
    if not isinstance(campaign, dict):
        return error("the host published no campaign facts")

    if campaign.get("complete") is True:
        return {"action": "done", "complete": True,
                "mission_count": campaign.get("mission_count")}

    presentation = state.get("presentation")
    if presentation:
        kind = presentation.get("kind") if isinstance(presentation, dict) else None
        name = presentation_kind_name(presentation)
        if name is None:
            return error(f"a terminal page has no readable modal kind: {kind!r}")
        if name not in DEBRIEFING_KINDS:
            return error(f"presentation kind {name} is not a debriefing; "
                         f"the walk will not answer it with a mission result")
        if planned_result not in DIALOG_RESULTS:
            return error(f"unknown planned result {planned_result!r}")
        return {"action": "answer_page", "kind": kind, "kind_name": name,
                "result": DIALOG_RESULTS[planned_result]}

    if campaign.get("awaiting_choice") is True:
        suggested = campaign.get("suggested_choice")
        accessible = campaign.get("accessible_mission_indices")
        if not isinstance(accessible, list):
            return error("the game published no accessible mission indices")
        if not isinstance(suggested, int) or isinstance(suggested, bool):
            return error("the suggested choice is missing on the map-selection screen")
        if suggested not in accessible:
            return error(f"suggested mission {suggested} is not accessible: {accessible}")
        return {"action": "choose_next", "mission_idx": suggested,
                "suggested_choice": suggested, "accessible": list(accessible),
                "hq_index": campaign_hq_index(campaign)}

    if planned_result not in DIALOG_RESULTS:
        return error(f"unknown planned result {planned_result!r}")
    return {"action": "end_mission", "result": planned_result}


# ── Barrier observations (pure) ──────────────────────────────────────────


def _phase_after(admission, phase):
    """Whether `admission` is past `phase` in the client's admission order."""
    try:
        return CLIENT_PHASE_ORDER.index(admission) > CLIENT_PHASE_ORDER.index(phase)
    except ValueError:
        return False


def barrier_reached(name, peer, sample):
    """Whether one `/state` sample shows `peer` at barrier `name`."""
    multiplayer = sample.get("multiplayer") or {}
    admission = multiplayer.get("admission")
    if name == "begin-sim":
        return multiplayer.get("begin_sim_frame") is not None
    if name == "content-ready":
        return peer["role"] == "client" and admission == CLIENT_CONTENT_PHASE
    if name == "snapshot-adopt":
        return peer["role"] == "client" and admission == CLIENT_SNAPSHOT_PHASE
    if name == "transition-commit":
        return multiplayer.get("pending_transition") is not None
    if name == "modal-ack":
        raise Unprovable(
            "section 3 grows `multiplayer` with no modal field, so `modal-ack` cannot be "
            "observed through /state and the corpus row is unprovable at this layer"
        )
    raise Unprovable(f"unknown barrier `{name}`")


def barrier_released(name, peer, sample):
    """Whether one sample shows the barrier released: the peer is past it."""
    multiplayer = sample.get("multiplayer") or {}
    admission = multiplayer.get("admission")
    if name == "begin-sim":
        return (barrier_reached(name, peer, sample)
                and multiplayer.get("admission") in RUNNING_PHASES)
    if name == "content-ready":
        return peer["role"] == "client" and _phase_after(admission, CLIENT_CONTENT_PHASE)
    if name == "snapshot-adopt":
        return peer["role"] == "client" and _phase_after(admission, CLIENT_SNAPSHOT_PHASE)
    if name == "transition-commit":
        pending = multiplayer.get("pending_transition")
        return pending is not None and not pending.get("awaiting")
    raise Unprovable(f"unknown barrier `{name}`")


def barrier_samples(name, state, trace, peer_seat=None):
    """Indices of the trace where `name` is `reached` or `released`."""
    hits = []
    for index, (peer, sample) in enumerate(trace):
        if peer_seat is not None and peer["seat"] != peer_seat:
            continue
        if state == "reached" and barrier_reached(name, peer, sample):
            hits.append({"seat": peer["seat"], "sample": index})
        elif state == "released" and barrier_released(name, peer, sample):
            hits.append({"seat": peer["seat"], "sample": index})
    return hits


# ── Assertion evaluation (pure) ──────────────────────────────────────────


def evaluate_log(expectation, texts, peers):
    """`log` over every peer's stderr, in seat order.

    Section 2's shape carries no peer field, so the promise is about the
    session's aggregated output; per-peer counts are recorded beside the verdict
    so a failure names who spoke. `count` is exact; `at_least` is the floor a
    line printed once per retry needs, because its exact number is a schedule.
    """
    needle = expectation.get("contains") or expectation.get("absent")
    counts = {peer["seat"]: texts.get(peer["seat"], "").count(needle) for peer in peers}
    observed = sum(counts.values())
    if "at_least" in expectation:
        wanted = expectation["at_least"]
        ok = observed >= wanted
        detail = f"`{needle}` appeared {observed} times in the peers' output, expected at least {wanted}"
        return ok, detail, counts
    wanted = expectation["count"]
    ok = observed == wanted
    detail = f"`{needle}` appeared {observed} times in the peers' output, expected {wanted}"
    return ok, detail, counts


def evaluate_barrier(expectation, record):
    name, state = expectation["barrier"], expectation["state"]
    # `absent` is denied by any *reached* sample: `barrier_samples` only knows
    # reached and released, so asking it for "absent" would count nothing and
    # pass the row for free.
    hits = barrier_samples(name, "reached" if state == "absent" else state, record["trace"])
    ok = not hits if state == "absent" else bool(hits)
    detail = f"`{name}` {state}: {len(hits)} of {len(record['trace'])} /state samples matched"
    return ok, detail, hits


def evaluate_exit(expectation, record):
    seats = expectation["peers"]
    status = expectation["status"]
    observed = {seat: record["statuses"].get(seat) for seat in seats}
    if status == EXIT_RUNNING:
        ok = all(value is None for value in observed.values())
    else:
        nonzero = status == "nonzero"
        ok = all(value is not None and (value != 0) == nonzero
                 for value in observed.values())
    return ok, f"exit status {status} for seats {seats}: {observed}", observed


def evaluate_final_operation(expectation, record):
    observed = {
        peer["seat"]: (((record["latest"].get(peer["seat"]) or {}).get("multiplayer") or {})
                       .get("final_operation"))
        for peer in record["peers"]
    }
    ok = all(value == expectation["operation"] for value in observed.values())
    return ok, f"final operation {expectation['operation']}: {observed}", observed


def still_booting(latest, seats):
    """Whether any seat has not yet answered `/state` with a frame.

    A peer that is still building its mission publishes no frame and no
    admission phase, so the session looks quiet for as long as its boot takes.
    That silence is the peer's, not the session's: a row that settled on it
    would read a slow boot as a stopped session.
    """
    return any((latest.get(seat) or {}).get("frame") is None for seat in seats)


def presentation_samples(record, seat):
    """Every `presentation` document one seat's samples carried, in order.

    `/state.presentation` is null unless the terminal flow is showing a page, so
    the list is the page's appearances and disappearances as they were observed.
    """
    return [sample.get("presentation")
            for peer, sample in record["trace"] if peer["seat"] == seat]


def evaluate_presentation(expectation, record):
    """The terminal page a seat showed, or that it left the one it showed.

    `shown` is a page appearing (of the named kind, when the row names one);
    `gone` is a page that appeared and a later sample with nothing on screen,
    which is what "this seat left the debriefing" means and what "the page was
    never reached" must not pass for.
    """
    state, kind = expectation["state"], expectation.get("kind")
    observed, problems = {}, []
    for seat in expectation["peers"]:
        samples = presentation_samples(record, seat)
        pages = [page for page in samples if page]
        named = [page for page in pages if kind is None or kind in (page.get("kind") or {})]
        left = any(page and None in samples[index + 1:]
                   for index, page in enumerate(samples))
        observed[seat] = {"samples": len(samples), "pages": len(pages),
                          "matching": len(named), "left": left}
        wanted = f"a page of kind {kind}" if kind else "a page"
        if not named:
            problems.append(f"seat {seat}: {wanted} never appeared in {len(samples)} samples")
        elif state == "gone" and not left:
            problems.append(f"seat {seat}: {wanted} appeared but was never left")
    detail = f"presentation {state} for seats {expectation['peers']}: {observed}"
    if problems:
        detail += "; " + "; ".join(problems)
    return not problems, detail, observed


def multiplayer_samples(record, seat):
    """Every `(frame, multiplayer block)` of one seat, in sampling order."""
    return [(sample.get("frame"), sample.get("multiplayer") or {})
            for peer, sample in record["trace"] if peer["seat"] == seat]


def hash_cadence(samples, every):
    """Why one seat's compared frames do not honour a `every`-frame cadence.

    `/state` reports only `last_compared_hash_frame`, so the cadence is read off
    consecutive samples: every compared frame is on the declared boundary, the
    counter never runs backwards, and when the peer advanced by less than two
    boundaries the counter must advance by exactly one. A larger step is only
    honest if the peer advanced far enough that the samples could not have seen
    the boundary in between, which is why the sampling interval is bounded here
    rather than assumed.

    A snapshot transition starts a new simulation generation: its frame counter,
    and with it the hash schedule, begins again (`begin_sim_frame` names the
    boundary). The rules therefore apply within one generation, and each
    generation that compares a hash must show a cadence of its own — a restart
    whose replacement mission compares once proves nothing about agreement.
    """
    if not samples:
        return ["no /state sample"]
    problems, compared_anywhere = [], set()
    for generation in _hash_generations(samples):
        problems += _generation_cadence(generation, every)
        compared_anywhere |= {multiplayer.get("last_compared_hash_frame")
                              for _, multiplayer in generation
                              if multiplayer.get("last_compared_hash_frame") is not None}
    if not compared_anywhere:
        problems.append("no hash comparison was ever observed")
    return problems


def _hash_generations(samples):
    """Split one seat's samples where a new simulation generation begins."""
    generations, current, marker = [], [], None
    for sample in samples:
        value = (sample[1] or {}).get("begin_sim_frame")
        if current and value != marker:
            generations.append(current)
            current = []
        marker = value
        current.append(sample)
    if current:
        generations.append(current)
    return generations


def _generation_cadence(samples, every):
    """`hash_cadence`'s rules inside one generation."""
    problems = []
    frames = [frame for frame, _ in samples]
    compared = [multiplayer.get("last_compared_hash_frame") for _, multiplayer in samples]
    for value in compared:
        if value is not None and value % every:
            problems.append(f"compared frame {value} is not a multiple of {every}")
    seen = sorted({value for value in compared if value is not None})
    if not seen:
        return problems
    advanced = max((frame for frame in frames if frame is not None), default=None)
    if len(seen) < 2 and advanced is not None and advanced >= seen[0] + every:
        problems.append(
            f"only one compared frame ({seen[0]}) was observed, so the {every}-frame "
            "cadence is unobservable")
    for index in range(1, len(samples)):
        before, after = compared[index - 1], compared[index]
        if before is None or after is None or after <= before:
            continue
        step = after - before
        if step % every:
            problems.append(
                f"compared frames jumped {before} -> {after}, a step that is not a "
                f"multiple of {every}")
        elif (frames[index] is not None and frames[index - 1] is not None
              and frames[index] - frames[index - 1] < 2 * every and step != every):
            problems.append(
                f"compared frames jumped {before} -> {after} while the peer advanced only "
                f"{frames[index] - frames[index - 1]} frames")
    return problems


def evaluate_hash_equal(expectation, record):
    """Section 1's oracle: the peers stay equal on the declared hash cadence."""
    peers, every = expectation["peers"], expectation["every"]
    observed, problems = {}, []
    for seat in peers:
        samples = multiplayer_samples(record, seat)
        desync = max((multiplayer.get("desync_count") or 0
                      for _, multiplayer in samples), default=0)
        compared = sorted({multiplayer.get("last_compared_hash_frame")
                           for _, multiplayer in samples
                           if multiplayer.get("last_compared_hash_frame") is not None})
        observed[seat] = {"last_compared_hash_frame": compared[-1] if compared else None,
                          "compared_frames": len(compared),
                          "desync_count": desync}
        if desync:
            problems.append(f"seat {seat}: {desync} desync(s) observed")
        problems += [f"seat {seat}: {problem}" for problem in hash_cadence(samples, every)]
    detail = (f"hash agreement for seats {peers} every {every}: {observed}"
              + ("" if not problems else "; " + "; ".join(problems)))
    return not problems, detail, observed


def evaluate_hash_diverged(expectation, record):
    peers = expectation["peers"]
    observed = {
        seat: max((multiplayer.get("desync_count") or 0
                   for _, multiplayer in multiplayer_samples(record, seat)), default=0)
        for seat in peers
    }
    ok = all(count >= 1 for count in observed.values())
    return ok, f"hash divergence counted on seats {peers}: {observed}", observed


HASH_CHAIN_PROXY = (
    "proxy: no reported desync on the observed cadence plus a genuine "
    "generation handoff, not raw hash continuity; /state carries no raw hash")


def _hash_chain_ticks(record):
    """The run's compared boundaries and genuine snapshot transitions.

    Returns a dict with: `ticks` (every compared frame, sorted), `observations`
    ((compared tick, sample frame, seat) in sample order), `transition_ticks`
    (frames where one seat moved between two real BeginSim generations),
    `transitions` (count of such moves), `generations` (seat -> list of its
    distinct non-null generations) and `disagreeing` (tick -> seats whose
    cumulative desync counter increased there).

    `begin_sim_frame` is null before the first BeginSim, so a null -> int change
    is the first mission's start, not a handoff: only changes between two
    non-null generations count, and only after that seat's first non-null value
    has been seen. A campaign mission rotation starts a fresh runtime at frame
    0 (`begin_sim_frame` returns to non-null after a null rebuild on the host,
    or a joining seat leaves `running` for `waiting_for_start` with its
    compared-hash counter reset on the new handoff map), so those genuine
    mission handoffs count as transitions too. `desync_count` is cumulative
    within a counter series, so only the sample where a seat's counter
    increased is recorded as disagreeing. The first sample of a series (initial
    boot, or a fresh process after a session cut/rejoin) has no earlier sample
    to compare against: a non-zero count there is attributed to that sample
    instead of being dropped, and a drop starts a new series so later increases
    stay falsifiable.
    """
    handoff_maps = {
        choice.get("screen", {}).get("map")
        for choice in record.get("campaign_choices", [])
        if isinstance(choice, dict)
        and choice.get("kind") == "handoff"
        and choice.get("from_mission") != choice.get("mission_idx")
        and choice.get("screen", {}).get("map")
    }
    ticks, transition_ticks, disagreeing = set(), set(), {}
    observations = []
    generations, previous_generation, previous_desync = {}, {}, {}
    seen_running, saw_non_null_generation = {}, set()
    seen_waiting_admission, max_seen_compared = set(), {}
    unattributed = {}
    transitions = 0
    for peer, sample in record["trace"]:
        seat = peer["seat"]
        multiplayer = sample.get("multiplayer") or {}
        frame = sample.get("frame")
        map_name = sample.get("map")
        admission = multiplayer.get("admission")
        generation = multiplayer.get("begin_sim_frame")
        compared = multiplayer.get("last_compared_hash_frame")
        desync = multiplayer.get("desync_count") or 0

        if generation is not None:
            seen = generations.setdefault(seat, [])
            if generation not in seen:
                seen.append(generation)
            is_new_mission_rebuild = (
                seat in saw_non_null_generation
                and previous_generation.get(seat) is None
            )
            is_new_mission_admission = (
                seen_running.get(seat) is True
                and (seat, map_name) not in seen_waiting_admission
                and (
                    map_name in handoff_maps
                    or (compared in (0, None) and max_seen_compared.get(seat, 0) > 0)
                )
                and admission in (
                    "waiting_for_start",
                    "host_waiting_for_begin",
                    "peer_waiting_for_begin",
                )
            )
            if admission in (
                "waiting_for_start",
                "host_waiting_for_begin",
                "peer_waiting_for_begin",
            ):
                seen_waiting_admission.add((seat, map_name))
            if (
                (seat in previous_generation
                    and previous_generation[seat] is not None
                    and generation != previous_generation[seat])
                or is_new_mission_rebuild
                or is_new_mission_admission
            ):
                transitions += 1
                if frame is not None:
                    transition_ticks.add(frame)
            saw_non_null_generation.add(seat)

        previous_generation[seat] = generation
        if admission == "running":
            seen_running[seat] = True
        if compared is not None:
            max_seen_compared[seat] = max(max_seen_compared.get(seat, 0), compared)

        new_series = seat not in previous_desync or desync < previous_desync[seat]
        increased = not new_series and desync > previous_desync[seat]
        if new_series and desync > 0:
            # No earlier sample in this series: a desync already visible on
            # the first poll is real, not a carry-over to ignore.
            tick = compared if compared is not None else frame
            if tick is not None:
                disagreeing.setdefault(tick, set()).add(seat)
                unattributed.setdefault(seat, []).append(tick)
        elif increased:
            tick = compared if compared is not None else frame
            if tick is not None:
                disagreeing.setdefault(tick, set()).add(seat)
        previous_desync[seat] = desync
        if compared is None:
            continue
        ticks.add(compared)
        observations.append((compared, frame, seat))
    return {"ticks": sorted(ticks), "observations": observations,
            "transition_ticks": sorted(transition_ticks), "transitions": transitions,
            "generations": generations, "disagreeing": disagreeing,
            "unattributed": unattributed}


def evaluate_hash_chain(expectation, record):
    """One continuous, equal hash chain across the whole run, transitions included.

    This is a named proxy, not a raw-hash claim: `/state` publishes a compared
    frame counter, a cumulative desync count and a generation marker, but no
    hash value. The oracle reads every sample the run recorded — never a
    per-row slice — and fails on a desync increase, an off-cadence tick, an
    unobserved cadence step inside one seat's generation (the sampling-frame
    bound of `hash_cadence`), or a missing genuine handoff. `/state` is
    sampled sparsely, so the merged tick list is not a consecutive-boundary
    chain: gaps between observed boundaries of different seats, or across a
    generation boundary, are sampling facts, not agreement gaps. Within one
    seat's generation the bound still applies exactly: a step wider than
    `every` between two observed compared frames fails when the seat advanced
    less than two boundaries between the samples that observed them.
    `observed` carries `first_disagreeing_tick` so `summary.json` names the
    place without a reader reconstructing it from the trace, and `detail`
    states the proxy limitation.
    """
    every = expectation["every"]
    include = expectation.get("include_transitions", True)
    chain = _hash_chain_ticks(record)
    ticks, transition_ticks = chain["ticks"], chain["transition_ticks"]
    disagreeing = chain["disagreeing"]

    problems = []
    if len(ticks) < 2:
        problems.append("a continuous chain needs at least two compared frames")
    for tick in ticks:
        if tick % every:
            problems.append(f"compared frame {tick} is not a multiple of {every}")
    # Per-seat, per-generation consecutiveness (see docstring). Group each
    # seat's samples by generation marker in trace order and apply the
    # sampling-frame bound inside each group only.
    for seat in sorted({peer["seat"] for peer, _ in record["trace"]}):
        samples = [(sample.get("frame"), (sample.get("multiplayer") or {}))
                   for peer, sample in record["trace"] if peer["seat"] == seat]
        for generation in _hash_generations(samples):
            problems += [f"seat {seat}: {problem}"
                         for problem in _generation_cadence(generation, every)]
    if include and chain["transitions"] < 1:
        problems.append("no genuine generation handoff was observed, so the handoff is unproved")

    first = min(disagreeing, default=None)
    for tick in sorted(disagreeing):
        where = "transition tick" if tick in transition_ticks else "tick"
        problems.append(f"desync at {where} {tick}: seats {sorted(disagreeing[tick])}")
    unattributed = chain["unattributed"]
    if unattributed:
        problems.append(
            "desync on the first sample of a counter series (boot or session "
            "cut/rejoin): "
            + ", ".join(f"seat {seat} at {seen}" for seat, seen in sorted(unattributed.items())))

    detail = (f"continuous hash chain every {every}: ticks {ticks}, "
              f"transitions {chain['transitions']}, first disagreeing tick {first}; "
              + HASH_CHAIN_PROXY
              + ("" if not problems else "; " + "; ".join(problems)))
    observed = {"ticks": ticks, "transitions": chain["transitions"],
                "first_disagreeing_tick": first,
                "seats": sorted({seat for owners in disagreeing.values() for seat in owners}),
                "unattributed_first_sample": unattributed,
                "basis": HASH_CHAIN_PROXY}
    return not problems, detail, observed


def evaluate_mission(expectation, record):
    """Each named seat has been through `count` missions and they are together.

    Entries are counted, not distinct maps: missions share map files and
    Sherwood recurs between every mission (H39 walked 35 completions over 9
    distinct maps), so a distinct-map count can never reach the completed
    count. An entry is a transition of the seat's published mission into a
    non-HQ mission — for the host, `campaign.current_mission` leaving the
    published Sherwood index; for a seat without campaign facts, leaving the
    Sherwood map for a mission map. Entries prove presence, not the exact
    completion total: `/state` sampling can miss the brief HQ frame between
    two missions (H39: 32 sampled entries for 35 completions, the three
    Pseudo resolutions completing from Sherwood without a sampled mission
    entry), so the completed count itself — published by the host's own
    campaign — is the total, and every named seat must show entries at
    least approaching it while sharing the final map. The seats must also
    be on the same map now: a session that handed the campaign to a second
    local save would leave them on different missions, and a seat left
    behind would show far fewer entries than the others.
    """
    seats = expectation["peers"]
    if expectation.get("count_from_campaign"):
        # The catalogue includes optional and mutually exclusive missions a
        # full H12 playthrough never enters. The claim is therefore about the
        # missions the game actually completed, not `mission_count`: requiring
        # the whole catalogue would fail a complete campaign for content the
        # game never offers on this path. A missing count is a failure, not a
        # fallback that would make the row vacuous.
        counts = [sample.get("campaign", {}).get("completed_mission_count")
                  for peer, sample in record["trace"]
                  if peer["seat"] == 0 and isinstance(sample.get("campaign"), dict)]
        counts = [value for value in counts
                  if isinstance(value, int) and not isinstance(value, bool) and value > 0]
        if not counts:
            return False, "the host published no campaign completed_mission_count", {"counts": counts}
        count = max(counts)
        source = "campaign.completed_mission_count"
    else:
        count, source = expectation["count"], "the scenario's count"
    maps = {seat: [] for seat in seats}
    for peer, sample in record["trace"]:
        if peer["seat"] in maps and sample.get("map"):
            if sample["map"] not in maps[peer["seat"]]:
                maps[peer["seat"]].append(sample["map"])
    current = {seat: (record["latest"].get(seat) or {}).get("map") for seat in seats}
    # HQ identity: the published Sherwood index (host facts) or the sherwood
    # map (any seat). Entries count transitions INTO a non-HQ mission.
    hq_index = HQ_MISSION_INDEX
    for peer, sample in record["trace"]:
        if peer["seat"] == 0 and isinstance(sample.get("campaign"), dict):
            hq_index = campaign_hq_index(sample["campaign"])
            break
    entered = {}
    for seat in seats:
        previous = None
        previous_index = None
        entries = 0
        for peer, sample in record["trace"]:
            if peer["seat"] != seat:
                continue
            facts = sample.get("campaign")
            if isinstance(facts, dict) and isinstance(facts.get("current_mission"), int):
                index = facts["current_mission"]
                here = index != hq_index
            elif sample.get("map"):
                index = None
                here = sample["map"] != "sherwood"
            else:
                continue
            # An entry is arriving at a mission: from HQ, from nowhere
            # published yet, or directly from another mission (a direct
            # game handoff with no sampled HQ frame between).
            if here and (previous is False or previous is None
                         or (index is not None and previous_index is not None
                             and index != previous_index)):
                entries += 1
            previous = here
            previous_index = index
        entered[seat] = entries
    together = len(set(current.values())) == 1 and current[seats[0]] is not None
    # Presence bound: sampled entries may undercount completions that land
    # with no sampled HQ frame between missions (H39 proof-7ea: 31 sampled
    # entries per seat for 35 completions — the Pseudo resolutions plus the
    # opening direct handoffs). A seat that trailed by more than that
    # sampling slack is a seat left behind, not an artifact. Exact equality
    # is not claimed (see docstring); the host's completed count remains
    # the total. The bound is one quarter of the claimed total, floored:
    # H39's own undercount is 4 of 35, and a seat actually left behind
    # trails by whole missions it never entered.
    slack = max(1, count // 4)
    ok = (all(value >= count - slack for value in entered.values())
          and all(value > 0 for value in entered.values()) and together)
    detail = (f"missions for seats {seats}: entered {entered} of {count} ({source}); "
              f"now on {current}; maps {maps}")
    return ok, detail, {"entered": entered, "current": current, "maps": maps,
                        "count": count, "source": source}


def _host_campaign_samples(record, seat=0):
    """The campaign facts the named seat published while the run was sampled."""
    return [sample["campaign"] for peer, sample in record["trace"]
            if peer["seat"] == seat and isinstance(sample.get("campaign"), dict)]


def evaluate_campaign(expectation, record):
    """The host published the game's own completion, and a peer published none.

    `complete` comes from the engine's canonical H12 boundary (Task 2), not from
    a driver count. The assertion is only satisfied by a sample showing it true
    and by the host still showing it at the end of the run.
    """
    seats = expectation["peers"]
    host = _host_campaign_samples(record, seats[0])
    latest = ((record["latest"].get(seats[0]) or {}).get("campaign") or {})
    complete_seen = [facts.get("complete") for facts in host if facts.get("complete") is True]
    peer_leaked = sorted({peer["seat"] for peer, sample in record["trace"]
                          if peer["seat"] != seats[0]
                          and isinstance(sample.get("campaign"), dict)})
    ok = bool(complete_seen) and latest.get("complete") is True and not peer_leaked
    detail = (f"host campaign facts: {len(host)} samples, complete seen "
              f"{len(complete_seen)}x, latest complete={latest.get('complete')}; "
              f"peer campaign leakage {peer_leaked}")
    return ok, detail, {"host_samples": len(host), "complete_samples": len(complete_seen),
                        "latest": latest, "peer_leaked": peer_leaked}


def evaluate_campaign_choice(expectation, record):
    """Every recorded decision is the game's own transition and its entry.

    A committed choice proves the host's suggestion, the `campaign_choice`
    event and the mission entered next. A direct handoff (a campaign with one
    accessible mission opens no map) honestly has no event and no HQ screen;
    its proof is the pair of live indices the game published and the mission
    the seats entered. Both shapes are read from recorded facts, so a guessed
    or replayed mission order cannot satisfy the assertion.
    """
    checked = []
    for choice in record.get("campaign_choices", []):
        item = {
            "kind": choice.get("kind", "choice"),
            "mission_idx": choice.get("mission_idx"),
            "suggested_choice": choice.get("suggested_choice"),
            "entered_idx": choice.get("entered_idx"),
            "from_mission": choice.get("from_mission"),
            "event_count": choice.get("game_event_count"),
            "event_seat": choice.get("game_event_seat"),
            "seat": choice.get("seat"),
            "screen": choice.get("screen") or {},
        }
        item["hq_index"] = campaign_hq_index(item["screen"])
        checked.append(item)
    seats = set(expectation["peers"])

    def proved(item):
        if item["kind"] == "handoff":
            return (item["seat"] in seats
                    and isinstance(item["mission_idx"], int)
                    and not isinstance(item["mission_idx"], bool)
                    and isinstance(item["from_mission"], int)
                    and not isinstance(item["from_mission"], bool)
                    and item["from_mission"] != item["mission_idx"]
                    and item["mission_idx"] == item["entered_idx"]
                    and item["event_count"] == 0
                    and item["screen"].get("current_mission") == item["mission_idx"]
                    and item["screen"].get("next_mission_idx") is None
                    and item["screen"].get("awaiting_choice") is not True)
        return (item["seat"] in seats
                and item["mission_idx"] is not None
                and item["mission_idx"] == item["suggested_choice"] == item["entered_idx"]
                and item["event_count"] == 1
                and item["event_seat"] == 0
                and item["screen"].get("current_mission") == item["hq_index"]
                and item["screen"].get("next_mission_idx") is None
                and item["screen"].get("awaiting_choice") is True
                and item["mission_idx"] in (item["screen"].get("accessible") or []))

    ok = bool(checked) and all(proved(item) for item in checked)
    detail = f"{len(checked)} recorded campaign choice(s): {checked}"
    return ok, detail, {"choices": checked}


def evaluate_campaign_rejoin(expectation, record):
    """A guest dropped at mission N >= 2 returned to that same N.

    The drop index comes from the walk's live `/state.campaign` at the moment
    the fault fires; the resume index comes from the host after the guest was
    admitted again. Neither is the threshold in the scenario file or a
    hardcoded mission one. The return window must show a new compared hash
    boundary on the declared cadence and no campaign facts from the guest.
    """
    peers, minimum, every = (expectation["peers"], expectation["min_index"],
                             expectation["every"])
    rejoins = [row for row in record.get("rejoins", [])
               if isinstance(row, dict) and row.get("seat") in peers]
    observed, problems = [], []
    if not rejoins:
        problems.append(f"no mid-campaign rejoin fired for seats {peers}")
    for row in rejoins:
        before, after = row.get("index_before"), row.get("index_after")
        boundary, leak = row.get("hash_boundary_after"), row.get("guest_campaign_leak")
        cursor = row.get("trace_cursor_before", 0)
        after_trace = record["trace"][cursor:]
        host = [sample for peer, sample in after_trace
                if peer["seat"] == 0 and isinstance(sample.get("campaign"), dict)]
        guest = [(sample.get("frame"), sample.get("multiplayer") or {})
                 for peer, sample in after_trace if peer["seat"] == row.get("seat")]
        host_indices = [sample["campaign"].get("current_mission") for sample in host]
        checked = {
            "seat": row.get("seat"), "identity": row.get("identity"),
            "drop_index": before, "resume_index": after,
            "host_index_after": host_indices[-1] if host_indices else None,
            "hash_boundary_after": boundary, "guest_campaign_leak": bool(leak),
        }
        observed.append(checked)
        if row.get("identity") != "same":
            problems.append(f"seat {row.get('seat')}: rejoin identity is {row.get('identity')!r}")
        if not isinstance(before, int) or isinstance(before, bool) or before < minimum:
            problems.append(f"seat {row.get('seat')}: drop index {before!r} is below {minimum}")
        if before == row.get("hq_index"):
            problems.append(f"seat {row.get('seat')}: the drop was on Sherwood, not a mission")
        if after != before or not any(index == before for index in host_indices):
            problems.append(
                f"seat {row.get('seat')}: dropped in {before!r} but the host is now "
                f"{host_indices[-1] if host_indices else None!r} and the guest is in {after!r}")
        same_generation = (row.get("hash_generation_before") is not None
                           and row.get("hash_generation_after")
                           == row.get("hash_generation_before"))
        if (not isinstance(boundary, int) or isinstance(boundary, bool)
                or (same_generation and row.get("hash_boundary_before") is not None
                    and boundary <= row["hash_boundary_before"])):
            problems.append(f"seat {row.get('seat')}: no new compared hash frame after the return")
        if leak or any(isinstance(sample.get("campaign"), dict)
                       for peer, sample in record["trace"]
                       if peer["seat"] == row.get("seat")):
            problems.append(f"seat {row.get('seat')}: the guest published campaign facts")
        desync = max((multiplayer.get("desync_count") or 0
                      for _, multiplayer in guest), default=0)
        if desync:
            problems.append(f"seat {row.get('seat')}: {desync} desync(s) after the return")
        if not guest:
            problems.append(f"seat {row.get('seat')}: no samples after the return")
        problems += [f"seat {row.get('seat')}: {problem}"
                     for problem in hash_cadence(guest, every)]
    detail = f"mid-campaign rejoin: {observed}"
    if problems:
        detail += "; " + "; ".join(problems)
    return not problems, detail, {"rejoins": observed}


def evaluate_campaign_resume(expectation, record):
    """H41: two real process runs on one host slot and roster, no guest save.

    The driver records one CP03-shaped row per process run: slot, roster,
    published mission index, guest slot writes and each seat's launch
    generations. A changed slot or roster, a guest write, a single run, an
    index that regresses or never progresses, or a seat that was not actually
    relaunched fails the row. The proxy's limit is stated in the detail and the
    observed record, not left to a reader of the code.
    """
    seats, minimum, guest_saves = (expectation["peers"], expectation["min_index"],
                                   expectation["guest_saves"])
    sessions = [row for row in record.get("sessions", []) if isinstance(row, dict)]
    problems, observed, indices = [], [], []

    def invalid_number(value, floor=0):
        return not isinstance(value, int) or isinstance(value, bool) or value < floor

    slot = assignments = None
    for position, row in enumerate(sessions[:2]):
        current_slot, current_assignments = row.get("slot"), row.get("assignments")
        index, writes = row.get("mission_index"), row.get("guest_save_writes")
        observed.append({
            "id": row.get("id"), "slot": current_slot, "mission_index": index,
            "assignments": current_assignments, "guest_save_writes": writes,
            "launches": row.get("launches"),
            "guest_campaign_leak": bool(row.get("guest_campaign_leak")),
        })
        where = f"session {position + 1}"
        if not isinstance(current_slot, str) or not current_slot:
            problems.append(f"{where}: no host slot identity")
        if not isinstance(current_assignments, dict) or not current_assignments:
            problems.append(f"{where}: no player assignments")
        if invalid_number(index, 1):
            problems.append(f"{where}: no published mission index ({index!r})")
        if invalid_number(writes):
            problems.append(f"{where}: no guest slot write count ({writes!r})")
        if isinstance(writes, int) and writes > guest_saves:
            problems.append(f"{where}: the guest wrote {writes} campaign slot(s)")
        if row.get("guest_campaign_leak"):
            problems.append(f"{where}: the guest published campaign facts")
        if position == 0:
            slot, assignments = current_slot, current_assignments
        else:
            if current_slot != slot:
                problems.append(f"{where}: slot {current_slot!r} is not the host slot {slot!r}")
            if current_assignments != assignments:
                problems.append(f"{where}: assignments changed from {assignments} "
                                f"to {current_assignments}")
        if isinstance(index, int) and not isinstance(index, bool):
            indices.append(index)

    if len(sessions) < 2:
        problems.append(f"only {len(sessions)} process run(s) recorded; two are required")
    else:
        if indices and indices[0] < minimum:
            problems.append(f"the cut was at mission {indices[0]}, below {minimum}")
        if len(indices) == 2 and indices[1] <= indices[0]:
            problems.append(f"the resume went from mission {indices[0]} to {indices[1]}")
        first_launches, second_launches = sessions[0].get("launches"), sessions[1].get("launches")
        for seat in seats:
            before = (first_launches or {}).get(str(seat)) or []
            after = (second_launches or {}).get(str(seat)) or []
            if not (before and after and max(after) > max(before)):
                problems.append(f"seat {seat}: no new process in the second run "
                                f"({before} -> {after})")

    detail = f"two-session resume: {observed} ({TWO_SESSION_PROXY})"
    if problems:
        detail += "; " + "; ".join(problems)
    return not problems, detail, {
        "sessions": len(observed), "rows": observed, "slot": slot,
        "assignments": assignments, "mission_indices": indices,
        "basis": TWO_SESSION_PROXY,
    }


def evaluate_terminal_matrix(expectation, record):
    """H42-H45: both seats pressed the action and both left a shown page.

    One row per press carries the mission index, the acting seat, the measured
    settle time and the page state of every seat. A press that was accepted but
    never closed the pages cannot satisfy the row, and neither can a seat that
    never showed a page in the first place.
    """
    seats, action, budget = (expectation["peers"], expectation["action"],
                             expectation["budget_s"])
    rows = [row for row in record.get("terminals", [])
            if isinstance(row, dict) and row.get("action") == action]
    problems, seen, observed = [], set(), []
    slowest = 0
    for row in rows:
        key = (row.get("mission_index"), action, row.get("pressed_by"))
        if key in seen:
            problems.append(f"duplicate {action} press by seat {row.get('pressed_by')} "
                            f"in mission {row.get('mission_index')}")
        seen.add(key)
        settle = row.get("settle_s")
        bound = min(budget, row.get("budget_s", budget))
        pages = {str(key): value for key, value in (row.get("pages") or {}).items()}
        shown = row.get("pages_shown") or []
        summary = {"mission_index": row.get("mission_index"), "action": action,
                   "pressed_by": row.get("pressed_by"), "settle_s": settle,
                   "budget_s": bound, "pages": pages}
        observed.append(summary)
        if not isinstance(settle, (int, float)) or isinstance(settle, bool):
            problems.append(f"seat {row.get('pressed_by')}: no bounded settle time")
        elif settle > bound:
            problems.append(f"seat {row.get('pressed_by')}: settled in {settle}s, "
                            f"budget {bound}s")
        else:
            slowest = max(slowest, settle)
        for seat in seats:
            if pages.get(str(seat)) != "gone":
                problems.append(f"seat {row.get('pressed_by')}: seat {seat} is on "
                                f"{pages.get(str(seat))!r}, expected 'gone'")
        if row.get("pressed_by") not in shown:
            problems.append(f"seat {row.get('pressed_by')} never showed a page")

    for seat in seats:
        if not any(row.get("pressed_by") == seat for row in rows):
            problems.append(f"no {action} press recorded for seat {seat}")

    detail = f"terminal {action}: {observed}"
    if problems:
        detail += "; " + "; ".join(problems)
    return not problems, detail, {"combinations": len(observed),
                                  "slowest_settle_s": slowest, "rows": observed}


def evaluate_expectation(expectation, record):
    """One `expect` entry against everything the run recorded."""
    verb = expectation["assert"]
    if verb == "log":
        return evaluate_log(expectation, record["texts"], record["peers"])
    if verb == "barrier":
        return evaluate_barrier(expectation, record)
    if verb == "exit":
        return evaluate_exit(expectation, record)
    if verb == "final-operation":
        return evaluate_final_operation(expectation, record)
    if verb == "hash-equal":
        return evaluate_hash_equal(expectation, record)
    if verb == "hash-chain":
        return evaluate_hash_chain(expectation, record)
    if verb == "hash-diverged":
        return evaluate_hash_diverged(expectation, record)
    if verb == "mission":
        return evaluate_mission(expectation, record)
    if verb == "presentation":
        return evaluate_presentation(expectation, record)
    if verb == "campaign":
        return evaluate_campaign(expectation, record)
    if verb == "campaign-choice":
        return evaluate_campaign_choice(expectation, record)
    if verb == "campaign-rejoin":
        return evaluate_campaign_rejoin(expectation, record)
    if verb == "campaign-resume":
        return evaluate_campaign_resume(expectation, record)
    if verb == "terminal-matrix":
        return evaluate_terminal_matrix(expectation, record)
    raise Unprovable(f"assertion `{verb}` is not implemented at the process layer")


# ── Evidence layout and prerequisites (pure) ─────────────────────────────


def run_directory(evidence, identifier):
    """The first free `<evidence>/<id>/<run>`; section 5 refuses a used one.

    `evidence` itself is checked by `require_empty`, so an operator never mixes
    two sessions' artifacts.
    """
    root = Path(evidence) / identifier
    root.mkdir(parents=True, exist_ok=True)
    run = 1
    while (root / str(run)).exists():
        run += 1
    path = root / str(run)
    path.mkdir()
    return path


def peer_summaries(scenario):
    """One entry per peer process: where it ran and how it ended."""
    return [
        {"name": peer.name, "seat": peer.seat, "role": peer.role, "port": peer.port,
         "install": str(peer.install), "log": str(peer.log),
         "samples": str(peer.samples), "launches": peer.launches,
         "exit": peer.exit_status()}
        for peer in scenario.peers
    ]


def hash_manifest(scenario):
    """Section 5's per-peer hash manifest, from the samples already collected.

    `/state` carries the compared frame and the desync count, not the hash value,
    so that is what a manifest can honestly record. The host's mission
    recordings travel beside it: the recorder writes one directory per mission
    into the install's `replays/`, so a run that re-enters its mission leaves two
    attempts and a host killed at frame zero leaves none. No `--record` names
    them, because a named directory cannot hold a second mission of the same
    process.
    """
    trace = scenario.record()["trace"] if scenario is not None else []
    return {
        "schema": 2,
        "samples": [
            {"seat": peer["seat"],
             "frame": sample.get("frame"),
             "compared_frame": (sample.get("multiplayer") or {}).get("last_compared_hash_frame"),
             "desync_count": (sample.get("multiplayer") or {}).get("desync_count")}
            for peer, sample in trace
        ],
        "recordings": [] if scenario is None else mission_recordings(scenario),
    }


def mission_recordings(scenario):
    """One entry per mission recording the host install holds, oldest first."""
    host = next((peer for peer in scenario.peers if peer.role == "host"), None)
    if host is None:
        return []
    root = Path(host.install) / "replays"
    if not root.is_dir():
        return []
    recordings = []
    for directory in sorted(path for path in root.iterdir()
                            if path.is_dir() and path.name.endswith(".mission")):
        mission = directory / "mission.json"
        recordings.append({
            "path": str(directory.relative_to(scenario.run)),
            "files": sorted(path.name for path in directory.iterdir() if path.is_file()),
            "mission_sha256": digest(mission) if mission.is_file() else None,
        })
    return recordings


def require_empty(path):
    """Section 5: a non-empty evidence directory is refused, not merged."""
    path = Path(path)
    if path.exists() and any(path.iterdir()):
        raise PrerequisiteMissing(f"evidence: {path} is not empty")


def require_prerequisites(binary, data, overlay=OVERLAY, which=shutil.which,
                          xlib=require_python_xlib):
    """Section 6: name every missing item instead of installing or skipping."""
    missing = []
    if not Path(binary).is_file():
        missing.append(f"binary: {binary} is not a file")
    if not Path(data).is_dir():
        missing.append(f"data root: {data} is not a directory")
    elif not any(entry.name.casefold() == "data" and entry.is_dir()
                 for entry in Path(data).iterdir()):
        missing.append(f"data root: {data} contains no Data/ (case-insensitive)")
    if not Path(overlay).is_dir():
        missing.append(f"core overlay: {overlay} is not staged in this checkout")
    for tool in ("unshare", "ip", "Xvfb"):
        if which(tool) is None:
            missing.append(f"executable: {tool} is not on PATH")
    try:
        supervised.require_supervisor()
    except supervised.SupervisionUnavailable as error:
        missing.append(str(error))
    try:
        xlib()
    except RuntimeError as error:
        missing.append(f"python-xlib: {error}")
    return missing


def install_facts(account_data):
    """Section 4: the `data_dir()/robin_hood` root a run must leave untouched.

    The account's data directory is a run-private one (`XDG_DATA_HOME`), not the
    real account's: a module that still resolves per-install state through
    `dirs::data_dir()` then writes where the runner can see it, instead of
    polluting the account and racing another agent's session on the same host.
    """
    return Path(account_data) / "robin_hood"


def snapshot_facts(path):
    """What a directory holds, without reading its contents."""
    if not path.exists():
        return {"path": str(path), "exists": False}
    entries = sorted(
        (entry.name, entry.stat().st_mtime_ns, entry.stat().st_size)
        for entry in path.iterdir()
    )
    return {"path": str(path), "exists": True, "entries": entries}


# ── Process plumbing ─────────────────────────────────────────────────────


def free_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def campaign_slot_files(directory):
    """Campaign save slot filenames under one install's `saves/` root, sorted.

    The save root also holds install-wide metadata and configuration
    (`profiles.json`, `keyconfigs.json`, `spellforge-trust.json`). Only
    per-profile campaign save slots live under `Profile_NNN/` (H41).
    """
    if not directory.is_dir():
        return []
    return sorted(
        str(relative)
        for path in directory.rglob("*")
        if path.is_file()
        and (relative := path.relative_to(directory)).parts
        and relative.parts[0].startswith("Profile_")
    )


def request(port, path, body=None, timeout=5):
    payload = None if body is None else json.dumps(body).encode()
    req = urllib.request.Request(f"http://127.0.0.1:{port}{path}", data=payload,
                                 headers={"Content-Type": "application/json"})
    try:
        with urllib.request.urlopen(req, timeout=timeout) as response:
            return json.load(response)
    except urllib.error.HTTPError as error:
        raw = error.read()
        try:
            return json.loads(raw)
        except json.JSONDecodeError:
            raise RuntimeError(f"HTTP {error.code} from {path}: {raw[:400]!r}") from error


# `queue_terminal_modal_dismissal` answers a step with this exact refusal when
# the seat owns no terminal page: the debriefing was already answered (by this
# seat, or by the host's decision on its copy) and the mission-end leaderboard
# is now the surface. It is the one refusal a resolve step treats as an answer.
TERMINAL_PAGE_ABSENT = (
    "blocked by mission-end leaderboard; dismiss it in the game before stepping")

# `SessionIngress::drop` answers a queued step with this refusal when the
# peer's mission session retired before the press landed: the shared
# decision already closed this seat's page, and the retirement is the
# mission transition itself, not a refusal to answer.
TERMINAL_SESSION_RETIRED = "mission ended before RPC request completed"


def dismissal_has_no_page(reply):
    """Whether a step was refused because the seat has no terminal page left."""
    return isinstance(reply, dict) and reply.get("error") in (
        TERMINAL_PAGE_ABSENT, TERMINAL_SESSION_RETIRED)


class Transcript:
    """`events.jsonl`, mirrored to stdout for an operator watching the run."""

    def __init__(self, path, started):
        self.started = started
        self.handle = path.open("w", buffering=1)

    def event(self, kind, **fields):
        record = {"elapsed_s": round(time.monotonic() - self.started, 3), "event": kind, **fields}
        self.handle.write(json.dumps(record) + "\n")
        print(json.dumps(record), flush=True)

    def close(self):
        self.handle.close()


class Peer:
    """One production process with its own install home, HTTP port and log."""

    def __init__(self, spec, name, scenario):
        self.seat = spec["seat"]
        self.role = spec["role"]
        # One X server per peer: a window is how a seat presses a key, and two
        # windows on one display cannot say whose key it was. Its unit TTL is
        # the scenario's backstop: the display must outlive the row, not end it
        # halfway through.
        self.xvfb, self.display = start_display(
            scenario.run, scenario.id, supervised_budget_s(scenario.expanded))
        self.start = spec.get("start", "launch")
        self.name = name
        self.scenario = scenario
        self.run = scenario.run
        self.install = self.run / "installs" / name
        self.cwd = self.run / "peers" / name / "cwd"
        self.log = self.run / "logs" / f"{name}.log"
        self.logs = [self.log]
        self.samples = self.run / "samples" / f"{name}.jsonl"
        self.process = None
        self.port = free_port()
        self.launches = 0
        for directory in (self.install, self.cwd, self.log.parent, self.samples.parent):
            directory.mkdir(parents=True, exist_ok=True)
        shutil.copytree(OVERLAY, self.cwd / "assets" / "core-datadir", dirs_exist_ok=True)
        (self.install / "mods").mkdir(exist_ok=True)

    def argv(self):
        scenario = self.scenario
        argv = [str(scenario.binary), "--no-sound", "--mp-nickname", self.name,
                "--http-server", str(self.port), "--mp-browser-join-links", "false",
                "--mission", scenario.defaults["mission"]]
        if self.role == "host":
            argv += ["--server", "--mp-expected-players",
                     str(scenario.defaults["expected_players"])]
            if scenario.expanded.get("campaign"):
                # A campaign is one host-owned session. A UI joiner learns it
                # from the lobby listing, but the harness forces --mission, so
                # a campaign joiner must be told explicitly.
                argv += ["--mp-campaign"]
        else:
            argv += ["--connect", json.dumps(scenario.connect)]
            if scenario.expanded.get("campaign"):
                # Forced --mission alone runs one mission and exits; the joiner
                # needs --mp-campaign to carry the host's session across. A
                # campaign session also needs the host's fixed roster size.
                argv += ["--mp-expected-players",
                         str(scenario.defaults["expected_players"]),
                         "--mp-campaign"]
        return argv

    def launch(self):
        env = os.environ.copy()
        for key in ("ROBINHOOD_SAVE_DIR", "ROBINHOOD_OVERLAY_DATA_DIRS", "ROBIN_WAIT_FOR_COMMAND",
                    "WAYLAND_DISPLAY"):
            env.pop(key, None)
        env.update(
            XDG_DATA_HOME=str(self.scenario.account_data),
            XDG_CONFIG_HOME=str(self.run / "account-config"),
            XDG_CACHE_HOME=str(self.run / "account-cache"),
            ROBINHOOD_DATA_DIR=str(self.scenario.data),
            ROBINHOOD_INSTALL_HOME=str(self.install),
            ROBINHOOD_MODS_DIR=str(self.install / "mods"),
            DISPLAY=self.display,
            WGPU_BACKEND="gl",
            RUST_LOG="info,robin_rs::game_session=debug,robin_rs::multiplayer=debug",
        )
        self.launches += 1
        argv = self.argv()
        # A cancelled agent kills its own process group, not a detached child's
        # new session. The transient unit is the real owner: its TTL bounds the
        # host even when nobody remains to call `signal()` or the run's finally.
        unit = supervised.unit_name(f"{self.scenario.id}-{self.name}-{self.launches}")
        budget = supervised_budget_s(self.scenario.expanded)
        wrapped = supervised.command(argv, unit=unit, budget_s=budget, env=env)
        with self.log.open("a") as handle:
            self.process = subprocess.Popen(wrapped, cwd=self.cwd, env=env,
                                            start_new_session=True, stdout=handle,
                                            stderr=subprocess.STDOUT)
        # `argv` in the evidence is the game's argv; the unit is recorded beside
        # it so a stopped host names the run it belonged to.
        self.process.unit = unit
        self.process.name = self.name
        self.scenario.events.event("launch", peer=self.name, seat=self.seat,
                                   pid=self.process.pid, port=self.port, argv=argv,
                                   install=str(self.install), display=self.display,
                                   launch=self.launches, unit=unit, budget_s=budget)

    def alive(self):
        return self.process is not None and self.process.poll() is None

    def exit_status(self):
        return None if self.process is None else self.process.poll()

    def text(self):
        """Every launch of this seat, in launch order.

        A `restart` with a fresh identity writes a new log file, but the seat is
        the same seat: an expectation about what "this peer" said must see the
        process it was before the restart too.
        """
        return "".join(ANSI.sub("", path.read_text(errors="replace")) for path in self.logs)

    def size(self):
        return self.log.stat().st_size if self.log.exists() else 0

    def signal(self, signum, why):
        if not self.alive():
            self.scenario.events.event("signal_skipped", peer=self.name, signal=signum,
                                       why=why, returncode=self.exit_status())
            return
        # Stop the unit first: killing only the wrapper's process group leaves
        # the service running until its TTL, which is a hang on a healthy run.
        unit = getattr(self.process, "unit", None)
        failures = supervised.stop(unit) if unit else []
        os.killpg(self.process.pid, signum)
        self.scenario.events.event("signal", peer=self.name, signal=signum, why=why,
                                   pid=self.process.pid, unit=unit, cleanup_failures=failures)


class ScenarioRun:
    """One expanded scenario: its peers, its faults, its clock and its trace."""

    def __init__(self, identifier, expanded, binary, data, run, events):
        self.id = identifier
        self.expanded = expanded
        self.binary = binary
        self.data = data
        self.run = run
        self.events = events
        self.defaults = expanded["defaults"]
        self.trace = []
        self.latest = {}
        self.account_data = run / "account-data"
        self.connect = None
        self.peers = []
        self.faults = list(expanded["faults"])
        self.resolves = [dict(step) for step in expanded.get("resolve", [])]
        self.fired = []
        self.last_fault_at = time.monotonic()
        self.activity = {}
        self.last_change = time.monotonic()
        self.last_frame = None
        self.last_presented = time.monotonic()
        self.dismissals = 0
        self.post_terminal_dismissals = 0
        self.hq_dismissals = 0
        # Story-modal announcements read from the host's `/events` ring. A new
        # announcement is a new page, so the dismissal budget re-arms per page
        # even when the page chain never moves the frame; one page that never
        # closes is announced once and still spends its cap.
        self.modal_announcements = 0
        self.dismissed_modal_announcements = 0
        self.modal_events_cursor = 0
        self.terminal_page_seen = False
        self.pages_seen = set()
        self.debriefing_pages_seen = set()
        # Campaign walk evidence: one entry per host-authoritative choice, with
        # the game event read back from `/events` and the mission entered next.
        self.choices = []
        # Mission indices whose direct game handoff has already been recorded,
        # so the imperative walk can both prove the handoff and still play the
        # mission the game entered without recording it twice.
        self.handoff_indices = set()
        self.events_cursor = 0
        self.walk_last_idx = None
        # H40's staged mid-campaign rejoin: one row per fired `rejoin` fault.
        self.rejoins = []
        # H41's two process runs: one CP03-shaped row per run, recorded around
        # the `session-cut` fault instead of inferred from process exit codes.
        self.sessions = []
        self.save_baseline = {}
        # H42-H45's terminal presses. A press is pending until both seats have
        # left a page they actually showed inside the bounded settle window.
        self.terminal_pending = []
        self.terminals = []

    # ── observation ────────────────────────────────────────────────────

    def sample(self, peer, state):
        record = {
            "peer": peer.seat,
            "name": peer.name,
            "frame": state.get("frame"),
            "map": state.get("map"),
            "multiplayer": state.get("multiplayer"),
            "presentation": state.get("presentation"),
            "campaign": state.get("campaign"),
        }
        with peer.samples.open("a") as handle:
            handle.write(json.dumps({"elapsed_s": round(time.monotonic() - self.events.started, 3),
                                     **record}) + "\n")
        if record["presentation"]:
            self.terminal_page_seen = True
            self.pages_seen.add(peer.seat)
            if presentation_kind_name(record["presentation"]) in DEBRIEFING_KINDS:
                self.debriefing_pages_seen.add(peer.seat)
        self.trace.append(({"seat": peer.seat, "role": peer.role}, record))
        self.latest[peer.seat] = record
        if peer.role == "client" and isinstance(state.get("campaign"), dict):
            # Task 3: a peer publishes `campaign: null`. A non-null value is a
            # guest writing its own copy of the campaign, which H40 forbids;
            # record the needle in that peer's log so the row's `log` assertion
            # has an observation to fail on.
            with peer.log.open("a") as handle:
                handle.write(f"{GUEST_SLOT_WRITE_NEEDLE}: seat {peer.seat} "
                             "published campaign facts\n")

    def poll(self):
        for peer in self.peers:
            if not peer.alive():
                continue
            try:
                state = request(peer.port, "/state", timeout=2)
            except (OSError, ValueError, RuntimeError, urllib.error.URLError):
                continue
            # A null frame is the HTTP layer answering during a mission rebuild,
            # not a live frame observation. Keep the last live frame/multiplayer
            # sample, but still record any terminal presentation the peer is
            # showing while its mission rebuilds (D28 / H39).
            if (isinstance(state, dict) and "frame" in state
                    and state["frame"] is not None):
                self.sample(peer, state)
            elif isinstance(state, dict) and "frame" in state:
                presentation = state.get("presentation")
                self.latest.setdefault(peer.seat, {})["presentation"] = presentation
                if presentation:
                    self.terminal_page_seen = True
                    self.pages_seen.add(peer.seat)
                    if presentation_kind_name(presentation) in DEBRIEFING_KINDS:
                        self.debriefing_pages_seen.add(peer.seat)
        self.seconds_since_change()
        self.keep_moving()
        self.resolve()
        self.settle_terminals()

    def refresh_modal_announcements(self):
        """Count the host's story-modal announcements since the last read.

        A synchronized story popup holds the frame until every seat
        acknowledges it, and a chain of popups opens one after another without
        moving the frame. `ModalAnnounced` is the observable that says a new
        page is on screen, so the dismissal budget can re-arm per page without
        becoming unbounded: one page that never closes is announced once.
        """
        host = next((peer for peer in self.peers if peer.seat == 0), None)
        port = getattr(host, "port", None)
        if port is None or not host.alive():
            return
        try:
            page = request(port, f"/events?since={self.modal_events_cursor}&limit=200",
                           timeout=2)
        except (OSError, ValueError, RuntimeError, urllib.error.URLError):
            return
        if not isinstance(page, dict):
            return
        next_seq = page.get("next_seq")
        if isinstance(next_seq, int) and next_seq < self.modal_events_cursor:
            # The ring belongs to a new process run: its sequence restarted,
            # so a cursor from the old run would page past everything.
            self.modal_events_cursor = 0
            self.modal_announcements = 0
            self.dismissed_modal_announcements = 0
            return
        for item in page.get("events") or []:
            if isinstance(item, dict) and item.get("kind") == "modal_announced":
                self.modal_announcements += 1
        if isinstance(next_seq, int):
            self.modal_events_cursor = next_seq

    def keep_moving(self):
        """Dismiss the in-game surface so the session's frame can advance.

        A running co-op session holds its frame for a story scroll until every
        seat acknowledges it, so an unattended pair sits at frame 0 forever
        (`multiplayer: announced story modal opening ... kind=PopupText`). Section
        3 gives this layer the graphical surface: the driver presses Return on
        every real Robin window, retrying at a bounded rate and recording each
        attempt. Nothing here steps the timeline; a session that still does not
        move is a hang, not something the driver papers over.
        """
        for peer in self.peers:
            # A presented terminal page is a decision to make, not a story
            # scroll: Return would answer it with the default and steal the
            # choice the row is about.
            if (self.latest.get(peer.seat) or {}).get("presentation"):
                self.last_presented = time.monotonic()
                return
        at_hq = False
        if self.terminal_page_seen and self.post_terminal_dismissals >= 2:
            # The page after the debriefing is the mission-end leaderboard's
            # notice. Two attempts cover it on both seats. In a single-mission
            # row, or on the campaign map itself, a further Return would be
            # input on the map the row is there to watch; inside the next
            # campaign mission, story scrolls still hold the frame until every
            # seat dismisses them, and the second notice reset the per-mission
            # dismissal budget above.
            campaign = (self.latest.get(0) or {}).get("campaign") or {}
            at_hq = campaign.get("current_mission") == campaign_hq_index(campaign)
            if not self.expanded.get("campaign"):
                return
        multiplayer = (self.latest.get(0) or {}).get("multiplayer") or {}
        if multiplayer.get("admission") not in RUNNING_PHASES:
            return
        frame = (self.latest.get(0) or {}).get("frame")
        if frame != self.last_frame:
            # A press that moved the frame proved the held surface answers to
            # Return, so the dismissal budget belongs to this stall, not to
            # the whole run: a campaign revisits the HQ and shows several
            # scrolls, and a per-run budget would leave the later ones held.
            self.last_frame = frame
            self.last_presented = time.monotonic()
            # A frame that moved is a different surface: the budget bounds
            # presses on one held page, not the whole campaign. Without this
            # re-arm a full-campaign walk spends its eight presses on the first
            # missions and stops dismissing later story scrolls, which then hold
            # their frame forever.
            self.dismissals = 0
            self.hq_dismissals = 0
            self.dismissed_modal_announcements = self.modal_announcements
            return
        if time.monotonic() - self.last_presented < SURFACE_RETRY_S:
            return
        self.refresh_modal_announcements()
        if self.modal_announcements != self.dismissed_modal_announcements:
            # A new page was announced while the frame stayed held: the budget
            # belongs to the page, not to the frame it holds. A single stuck
            # page is announced once, so this re-arms per page without making
            # the cap unbounded.
            self.dismissed_modal_announcements = self.modal_announcements
            self.dismissals = 0
            self.hq_dismissals = 0
        if at_hq:
            # The HQ is not only a map: entering a mission can leave a
            # synchronized story popup holding frame 0 until every seat
            # acknowledges it, exactly like a mission scroll. Spend a bounded
            # budget on the presses actually sent; once it is gone, a further
            # Return would be plain map input, so stop.
            if self.hq_dismissals >= HQ_DISMISSAL_BUDGET:
                return
            self.hq_dismissals += 1
        if self.dismissals >= MAX_DISMISSALS:
            if self.dismissals == MAX_DISMISSALS:
                self.dismissals += 1
                self.events.event("surface_stalled", frame=frame,
                                  attempts=MAX_DISMISSALS,
                                  detail="no frame advance after dismissing every surface")
            return
        self.dismissals += 1
        if self.terminal_page_seen:
            self.post_terminal_dismissals += 1
            if self.post_terminal_dismissals == 2:
                self.dismissals = 0
                self.hq_dismissals = 0
        self.last_presented = time.monotonic()
        windows = []
        for peer in self.peers:
            # Each seat has its own display, so the surface is dismissed on the
            # one that is showing it.
            if not peer.alive():
                continue
            try:
                outcome = input_worker.dismiss_briefings(peer.display, self.run)
            except RuntimeError as error:
                self.events.event("surface_dismissal_failed", attempt=self.dismissals,
                                  peer=peer.name, error=str(error))
                continue
            if outcome["refused"]:
                # A window that stayed alive but never accepted Return is a
                # failed dismissal, not a vanished surface.
                self.events.event("surface_dismissal_failed", attempt=self.dismissals,
                                  peer=peer.name,
                                  error=f"windows refused Return: {outcome['refused']}")
            elif not outcome["windows"]:
                # Every target was destroyed between enumeration and input:
                # there is no surface left to dismiss, which is not a failure.
                self.events.event("surface_nothing_to_dismiss", attempt=self.dismissals,
                                  peer=peer.name)
            windows += outcome["windows"]
        self.events.event("surface_dismissed", attempt=self.dismissals, frame=frame,
                          windows=windows)

    def dismiss_held_surface(self, frame, admission, held, dismissals, budget, event):
        """Spend one bounded Return sweep on a frame that stopped moving.

        A synchronized story popup holds the frame until every seat
        acknowledges it, so a readback that only observes state would sit on
        it forever. `held` is the `(frame, since)` stall being tracked; a
        changed frame re-arms the clock and the budget, because the budget
        bounds presses on one held page, not the whole run. Sherwood entry
        can chain PopupText 0, 1, 2... on the one held frame, so a newly
        announced story page (the same `modal_announced` counting
        `keep_moving` reads) re-arms the budget too: a page that never
        closes is announced once and still spends its cap. Nothing is
        pressed while admission is not running, after `budget` sweeps
        on the page, or before `SURFACE_RETRY_S`: a frame that advances
        is never peppered with Return. Returns the updated
        `(held, dismissals)`.
        """
        now = time.monotonic()
        if frame != held[0]:
            self.dismissed_modal_announcements = self.modal_announcements
            return (frame, now), 0
        if admission not in RUNNING_PHASES or now - held[1] < SURFACE_RETRY_S:
            return held, dismissals
        self.refresh_modal_announcements()
        if self.modal_announcements != self.dismissed_modal_announcements:
            # A new page was announced while the frame stayed held: the
            # budget belongs to the page, not to the frame it holds.
            self.dismissed_modal_announcements = self.modal_announcements
            dismissals = 0
        if dismissals >= budget:
            return held, dismissals
        windows = []
        for peer in self.peers:
            if peer.alive() and getattr(peer, "display", None):
                try:
                    outcome = input_worker.dismiss_briefings(peer.display, self.run)
                except RuntimeError as error:
                    # Same failed-dismissal boundary `keep_moving` uses: a
                    # worker timeout or exit under load is recorded and the
                    # bounded budget still applies, never an unhandled row
                    # death on the readback path (H40).
                    self.events.event("surface_dismissal_failed",
                                      attempt=dismissals + 1, peer=peer.name,
                                      error=str(error))
                    continue
                windows += outcome["windows"]
        self.events.event(event, attempt=dismissals + 1, frame=frame, windows=windows)
        return held, dismissals + 1

    def booting(self):
        """Whether a live peer has not yet published a frame (see `still_booting`)."""
        return still_booting(self.latest, [peer.seat for peer in self.peers if peer.alive()])

    def seconds_since_change(self):
        """Seconds since any live peer last advanced its frame or admission phase."""
        changed = False
        for peer in self.peers:
            if not peer.alive():
                continue
            state = self.latest.get(peer.seat) or {}
            marker = (state.get("frame"), (state.get("multiplayer") or {}).get("admission"))
            if self.activity.get(peer.seat) != marker:
                self.activity[peer.seat] = marker
                changed = True
        if changed:
            self.last_change = time.monotonic()
        return time.monotonic() - self.last_change

    def record(self):
        return {
            "texts": {peer.seat: peer.text() for peer in self.peers},
            "peers": [{"seat": peer.seat, "role": peer.role} for peer in self.peers],
            "trace": self.trace,
            "statuses": {peer.seat: peer.exit_status() for peer in self.peers},
            "latest": self.latest,
            "campaign_choices": self.choices,
            "rejoins": self.rejoins,
            "sessions": self.sessions,
            "terminals": self.terminals,
        }

    # ── waits ──────────────────────────────────────────────────────────

    def settle_terminals(self):
        """Close the bounded wait opened by each terminal press (D23).

        A `/step-forward` acceptance is not the outcome: the claim is that both
        seats left a page they had actually shown. A pending press stays pending
        until the next `/state` samples show no presentation on either seat; if
        that never happens inside the row's budget, this is a named deadline,
        not a row that passes on the press alone.

        A walk-answer pending also re-posts: a seat can publish its page after
        the answer's first press round (H39 mission 24: the guest sat a frame
        ahead on an intervening PopupText while the host showed the
        FinalDebriefing, so the walk pressed the host alone). Each seat is
        pressed at most once per answer — the engine refuses a second press
        while its first decision is retained (D25) — and a seat whose press
        the session already answered counts as pressed, exactly as in
        `walk_act`.
        """
        if not self.terminal_pending:
            return
        now = time.monotonic()
        # A process that has exited has left its page by definition: its last
        # sample can still carry the presentation it showed before the commit.
        shown = {}
        for peer in self.peers:
            alive = peer.alive() if callable(getattr(peer, "alive", None)) else True
            shown[peer.seat] = alive and bool(
                (self.latest.get(peer.seat) or {}).get("presentation"))
        if any(shown.values()):
            for pending in self.terminal_pending:
                kind = pending.get("kind")
                if kind is not None and callable(getattr(self, "answer", None)):
                    self.repost_walk_answer(pending, kind)
                budget = min(pending["budget_s"], TERMINAL_SETTLE_BUDGET_S)
                if now - pending["pressed_at"] > budget:
                    still = [seat for seat, value in shown.items() if value]
                    raise ScenarioDeadline(
                        f"terminal {pending['action']} by seat {pending['pressed_by']} did not "
                        f"settle within {pending['budget_s']}s: seat(s) {still} still showed "
                        "a terminal page")
            return
        for pending in list(self.terminal_pending):
            row = {
                "mission_index": pending["mission_index"],
                "action": pending["action"],
                "pressed_by": pending["pressed_by"],
                "settle_s": round(now - pending["pressed_at"], 3),
                "budget_s": pending["budget_s"],
                "pages": {str(seat): ("gone" if seat in self.debriefing_pages_seen
                                      else "absent")
                          for seat in shown},
                "pages_shown": sorted(self.debriefing_pages_seen),
            }
            self.terminal_pending.remove(pending)
            self.terminals.append(row)
            self.events.event("terminal_settled", **row)

    def repost_walk_answer(self, pending, kind):
        """Press each not-yet-pressed seat now showing the walk's page.

        The seat set is the pending's own record, so a seat accepted in the
        answer's first round is never pressed again (the engine refuses a
        second press while the first decision is retained, D25) and a seat
        that publishes the page during the settle is pressed the poll it
        appears (H39 mission 24). A refusal because the session already
        closed that seat's copy is the same answer, as in `walk_act`.
        """
        body = {
            "n": 1,
            "auto_dismiss": False,
            "synchronized_multiplayer": True,
            "dismissals": [{"kind": kind, "result": pending["result"]}],
        }
        description = f"campaign walk dismissal {pending['result']}"
        pressed = pending.setdefault("pressed_seats", [])
        for seat_peer in self.peers:
            if seat_peer.seat in pressed or not seat_peer.alive():
                continue
            presentation = (self.latest.get(seat_peer.seat) or {}).get("presentation")
            if not presentation or presentation.get("kind") != kind:
                continue
            reply = self.answer(seat_peer, "/step-forward", body, description)
            if dismissal_has_no_page(reply):
                self.events.event("walk_answered_by_session", peer=seat_peer.name,
                                  reply=reply)
                pressed.append(seat_peer.seat)
                continue
            if not isinstance(reply, dict) or "error" in reply:
                raise RuntimeError(
                    f"{seat_peer.name}: /step-forward refused {description}: {reply}")
            self.events.event("walk_answer", peer=seat_peer.name, request=body, reply=reply)
            pressed.append(seat_peer.seat)

    def wait(self, description, predicate, seconds=BOOT_S):
        """Poll until `predicate`, bounded by this layer's deadline (section 5).

        Returns the predicate's value, so a wait that observes something (a
        connect string, an endpoint) hands it to the caller instead of re-reading
        state that may have moved.
        """
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            self.poll()
            self.dispatch_faults()
            value = predicate()
            if value:
                self.events.event("observed", description=description)
                return value
            time.sleep(0.1)
        raise ScenarioDeadline(f"timed out after {seconds:g}s waiting for {description}")

    def settle(self):
        """Wait until the scenario's promises can be judged, or it is a hang.

        Three rules meet here. The timeline comes first: while a fault is still
        due, the session is not over. Then every row is read `SETTLE_S` after its
        last fault, so the killed or refused peer has had its window even when a
        promise already holds — a negative promise ("the host released no
        BeginSim") is only worth reading after the reaction it denies has had
        time to happen. Only then are positive expectations waited for; and while
        one of them is an `exit`, the session is never called settled for being
        quiet, because a peer whose drop opened its reconnect budget sits silent
        for that budget before it publishes the fatal (section 1's bounded
        reconnect). Every other unmet promise is a failed assertion (exit 1) once
        nothing moves: the deadline only fires while the session is still moving
        and a barrier never releases. A peer that has published no frame yet is
        still building its mission, so its silence is not the session's and the
        quiet rule waits for it.
        """
        positives = [
            expectation for expectation in self.expanded["expect"]
            if expectation["assert"] in POSITIVE_ASSERTIONS
            and expectation.get("state") != "absent"
            and not (expectation["assert"] == "exit"
                     and expectation["status"] == EXIT_RUNNING)
        ]
        exit_pending = any(expectation["assert"] == "exit" for expectation in positives)
        # A row may promise a state the game reaches on its own schedule — the
        # modal acknowledgement budget is five minutes — so the scenario's own
        # `settle_deadline_s` extends this wait and nothing else does.
        deadline = time.monotonic() + max(SESSION_DEADLINE_S,
                                          self.expanded.get("settle_deadline_s", 0))
        while time.monotonic() < deadline:
            self.poll()
            self.dispatch_faults()
            if self.faults or self.resolves:
                time.sleep(0.1)
                continue
            if time.monotonic() - self.last_fault_at < SETTLE_S:
                time.sleep(0.1)
                continue
            if positives and all(self.holds(item) for item in positives):
                self.events.event("settled", description="every positive expectation observed")
                return
            if not exit_pending and not self.booting() and \
                    self.seconds_since_change() >= QUIET_S:
                self.events.event("settled", description="no peer is moving",
                                  quiet_s=QUIET_S)
                return
            time.sleep(0.1)
        unmet = []
        for item in positives:
            ok, detail, _ = evaluate_expectation(item, self.record())
            if not ok:
                unmet.append(f"{item}: {detail}")
        raise ScenarioDeadline(
            f"timed out after {max(SESSION_DEADLINE_S, self.expanded.get('settle_deadline_s', 0))}s "
            f"settling the session; {len(unmet)} "
            "positive expectation(s) never became observable: "
            + "; ".join(unmet)
        )

    def holds(self, expectation):
        ok, _, _ = evaluate_expectation(expectation, self.record())
        return ok

    # ── faults ─────────────────────────────────────────────────────────

    def due(self, fault):
        at = fault["at"]
        if "frame" in at:
            # The session's frame counter, which is the host's: `join_at_frame`
            # schedules a join against the same timeline, and a peer's own
            # counter is meaningless before it has been admitted.
            state = self.latest.get(0) or {}
            return state.get("frame") is not None and state["frame"] >= at["frame"]
        if "mission_index" in at:
            # H40 is staged by the walk's published mission index, not by a
            # frame the driver guessed. Fire only inside a running mission: not
            # at Sherwood, not while a committed next mission is rebuilding and
            # not while a page is a decision the walk must make first.
            facts = (self.latest.get(0) or {}).get("campaign") or {}
            index = facts.get("current_mission")
            return (isinstance(index, int) and not isinstance(index, bool)
                    and index >= at["mission_index"]
                    and index != campaign_hq_index(facts)
                    and facts.get("next_mission_idx") is None
                    # The last walk action was the Sherwood choice that entered
                    # this mission, not an end/answer already in flight.
                    and self.walk_last_idx != index
                    and not any((self.latest.get(seat) or {}).get("presentation")
                                for seat in (0, 1))
                    # A kill injects no command, so a one-frame skew is safe;
                    # demanding exact alignment could starve the fault.
                    and self.cursors_aligned(max_skew=1))
        # A barrier trigger counts the barrier's observations across the session:
        # the barrier is a session event, and a client-side barrier never appears
        # on the host's own samples. A frame trigger reads the host's counter.
        seen = len(barrier_samples(at["barrier"], "reached", self.trace))
        return seen > at["after"]

    def cursors_aligned(self, max_skew=0):
        """Whether live peers' frame cursors agree closely enough to inject a command.

        A joining seat can run frames ahead of the host. Posting a host-authored
        command while that skew is open makes it a late input on the client; its
        rollback replay can still diverge from the host's forward tick (D12 /
        #83, D21/D24). Waiting for zero skew before injection is a test
        precondition on the driver, not a weakening of `hash-equal`.
        """
        frames = [
            (self.latest.get(peer.seat) or {}).get("frame")
            for peer in self.peers
            if peer.alive()
        ]
        frames = [frame for frame in frames if isinstance(frame, int)]
        if len(frames) < 2:
            return False
        return max(frames) - min(frames) <= max_skew

    def cursors_safe_to_inject(self, allow_peer_lag=False):
        """Whether a host-authored command is safe to post now.

        The dangerous direction is a peer PREDICTING ahead of the host: the
        command echo lands as a late input and the rollback replay can
        diverge (D12/#83, D21/D24). A peer LAGGING behind the host clock is
        the opposite shape — it has not simulated the command's frame yet,
        so the echo arrives as a future input, never a late one. In a long
        free-running Sherwood phase the peer ticks slightly slower and the
        lag never closes (H39 853s hang: lag 16->38, hashes agreeing at
        every compared frame), so exact equality is unsatisfiable there.
        ``allow_peer_lag`` admits that shape for the HQ commit choice only;
        every other replicated post keeps the exact-equality wait.
        """
        if not allow_peer_lag:
            return self.cursors_aligned()
        frames = {}
        for peer in self.peers:
            if not peer.alive():
                continue
            frame = (self.latest.get(peer.seat) or {}).get("frame")
            if isinstance(frame, int):
                frames[peer.seat] = frame
        if len(frames) < 2:
            return False
        host_frame = frames.get(0)
        if host_frame is None:
            return False
        # No peer ahead of the host by more than the one-frame tolerance the
        # other driver gates already use; lag behind is admitted.
        return all(host_frame - frame >= -1 for frame in frames.values())

    def require_live(self, description):
        """Fail now when a seat this wait needs has exited.

        A wait reads the frame cursor from every seat. A dead peer publishes no
        further sample, so the wait can only end at its deadline; naming the
        exited seat and its status keeps that deadline for a seat that is alive
        but stuck. Faults are not dispatched inside these waits, so a seat that
        is gone here will not come back on its own.
        """
        for peer in self.peers:
            if not peer.alive():
                raise ScenarioDeadline(
                    f"{peer.name} (seat {peer.seat}) exited with status "
                    f"{peer.exit_status()} while waiting to {description}")

    def wait_for_cursors(self, description, allow_peer_lag=False):
        """Poll until both live seats publish the same frame cursor.

        Every replicated `PlayerCommand` the driver posts is stamped with the
        host's frame and echoed to the client. When the client is predicting
        frames ahead, the echo lands as a late input: the client rewinds and
        replays, and the frame-75 LeaveMissionNow comparison (#128) and the
        frame-175 mission-2 walk (D24) desynced on exactly that shape.
        `dispatch_faults` already holds `command` / `script-win` to this
        precondition; the other replicated POSTs must hold it too. A seat that
        never catches up raises a named deadline instead of posting anyway.

        With ``allow_peer_lag`` (the HQ commit choice only), a peer lagging
        BEHIND the host clock satisfies the wait immediately: that direction
        cannot produce a late input (see `cursors_safe_to_inject`), and in a
        long Sherwood phase exact equality never occurs. The symmetrical
        predicting-ahead direction still waits for zero skew.
        """
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        while time.monotonic() < deadline:
            self.require_live(description)
            if self.cursors_safe_to_inject(allow_peer_lag=allow_peer_lag):
                return
            self.poll()
            time.sleep(0.1)
        frames = ", ".join(
            f"seat {peer.seat} ({peer.name}) "
            f"frame={(self.latest.get(peer.seat) or {}).get('frame')}"
            for peer in self.peers)
        raise ScenarioDeadline(
            f"frame cursors stayed apart while waiting to {description}: {frames}")

    def dispatch_faults(self):
        for fault in list(self.faults):
            if not any(peer.seat == fault["peer"] for peer in self.peers):
                continue
            if not self.due(fault):
                continue
            # These verbs inject a host-authored command that every seat applies
            # at its own frame. A lagging seat would read it as a late input and
            # roll it back into a different mission phase (D12 / #83): H38's
            # scripted win, the walk's mission result, and H23's `/mission-result`
            # all need the same zero-skew precondition as `command`. A
            # `mission-result` posted while the client predicts ahead races the
            # client's own per-frame orientation echo into a rollback that
            # reconstructs the target frame without the host's mission-end
            # command, desyncing the frame-50 hash comparison.
            if fault["fault"] in ("command", "script-win", "mission-result") and not self.cursors_aligned():
                continue
            self.faults.remove(fault)
            self.apply(fault)

    def peer(self, seat):
        return next(peer for peer in self.peers if peer.seat == seat)

    def apply(self, fault):
        peer = self.peer(fault["peer"])
        verb = fault["fault"]
        self.fired.append(fault)
        self.last_fault_at = time.monotonic()
        self.events.event("fault", peer=peer.name, fault=verb, at=fault["at"])
        if verb == "kill":
            peer.signal(signal.SIGKILL, "corpus kill")
        elif verb == "stop":
            peer.signal(signal.SIGSTOP, "corpus stop")
        elif verb == "continue":
            peer.signal(signal.SIGCONT, "corpus continue")
        elif verb == "restart":
            self.restart(peer, fault)
        elif verb == "rejoin":
            self.rejoin(peer, fault)
        elif verb == "session-cut":
            self.session_cut(fault)
        elif verb == "mission-result":
            self.end_mission(peer, fault)
        elif verb == "script-win":
            self.script_win(peer)
        elif verb == "console":
            self.post(peer, "console", "/console",
                      {"command": fault["command"]}, f"console {fault['command']}")
        elif verb == "command":
            self.post(peer, "command", "/command", fault["command"], "player_command")
        elif verb == "native":
            self.post(peer, "native", "/native",
                      {"op": fault["op"], "args": fault["args"]}, "native")
        elif verb == "key":
            input_worker.client_key(peer.display, fault["key"], self.run)
            self.events.event("key", peer=peer.name, key=fault["key"])
        else:
            raise Unprovable(f"fault verb `{verb}` is not implemented at the process layer")

    def post(self, peer, name, path, body, description):
        """One dev-surface request, so a refusal names itself instead of timing out."""
        reply = self.answer(peer, path, body, description)
        if not isinstance(reply, dict) or "error" in reply:
            raise RuntimeError(f"{peer.name}: {path} refused {description}: {reply}")
        self.events.event(name, peer=peer.name, request=body, reply=reply)
        return reply

    def answer(self, peer, path, body, description):
        """Send one request and return its reply, refusal included.

        A caller that can act on a specific refusal reads it here; every other
        caller goes through `post`, where a refusal fails the row.
        """
        try:
            return request(peer.port, path, body)
        except (OSError, ValueError, RuntimeError, urllib.error.URLError) as error:
            raise RuntimeError(f"{peer.name}: {path} {description} failed: {error}") from error

    def end_mission(self, peer, fault):
        """The host ends the mission through its own terminal flow.

        A won result no longer ends the mission on the request's tick: it raises
        `LeaveMissionNow` and leaves the mission running until a player confirms
        the prompt (`GameCode::LevelInProgress`). Without that confirmation no
        debriefing opens and the row hangs, so a won result finishes the same
        player leave the scripted-victory path sends.
        """
        self.post(peer, "mission_result", "/mission-result", {"result": fault["result"]},
                  f"mission-result {fault['result']}")
        if fault["result"] == "won":
            self.confirm_win_leave(peer, "mission_result_leave")

    def confirm_win_leave(self, peer, name):
        """Send the real `QuitMissionRequested` once the win has been applied.

        The yielded win and the forced won result both keep the mission in
        progress for the frame that raises the leave prompt. Sending the leave
        before that frame would read `mission_won == false` and abort instead, so
        wait for the frame to advance exactly as the scripted-victory path does.
        """
        start = (self.latest.get(peer.seat) or {}).get("frame")
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        frozen_frames = None
        frozen_since = None
        while time.monotonic() < deadline:
            self.require_live("confirm the leave after the win prompt")
            self.poll()
            frame = (self.latest.get(peer.seat) or {}).get("frame")
            # The leave is replicated: a predicting client that receives it
            # after advancing its own frame rewinds and replays it. Wait for
            # the same zero-skew precondition `dispatch_faults` applies to
            # injected commands (#128 / D24), so the echo lands at one frame
            # on both seats instead of becoming a late input.
            if frame is not None and (start is None or frame >= start + 2):
                if self.cursors_aligned():
                    break
                # A skew whose frames are still moving closes on its own;
                # a skew whose frames have stopped moving never will
                # (H39 mission 28: host 2 / peer 3 frozen behind an
                # unacknowledged PopupText, so zero skew was unreachable by
                # construction and this wait deadlocked to its deadline
                # without ever posting). Once every live frame is measured
                # unchanged for a held-surface interval, the post itself is
                # what resolves the stall: the win is already latched on
                # both seats, so the echo only sets the quit flag.
                frames = tuple(
                    (self.latest.get(other.seat) or {}).get("frame")
                    for other in self.peers if other.alive())
                if all(isinstance(value, int) for value in frames):
                    if frames == frozen_frames:
                        if time.monotonic() - frozen_since >= SURFACE_RETRY_S:
                            self.events.event(
                                "walk_leave_frozen_skew", peer=peer.name,
                                frame=frame, frames=list(frames))
                            break
                    else:
                        frozen_frames = frames
                        frozen_since = time.monotonic()
                else:
                    frozen_frames = None
                    frozen_since = None
            time.sleep(0.1)
        else:
            observed = ", ".join(
                f"seat {other.seat} ({other.name}) "
                f"frame={(self.latest.get(other.seat) or {}).get('frame')} "
                f"admission={((self.latest.get(other.seat) or {}).get('multiplayer') or {}).get('admission')}"
                for other in self.peers)
            raise ScenarioDeadline(
                f"{peer.name}: the frame did not advance after the win prompt "
                f"(start frame {start}), or the seats' cursors did not align for "
                f"the leave confirmation: {observed}")
        self.post(peer, name, "/command", "QuitMissionRequested",
                  "player leave confirmation")

    def script_win(self, peer):
        """Win by the game's own scripted path, then leave as a player would.

        `HarnessScriptedWin` is the replicated form of the `HarnessMarkMissionWon`
        native: it rides the command stream so every seat latches the
        `EngineCommand::Win` at one authoritative frame, exactly as
        `ForceMissionEnd { Won }` does. Posting the per-seat native to each seat
        separately froze the seats on the frames they each processed it (a
        one-frame skew), which made the replicated leave a late input on the
        predicting seat (D12 / #83, D24 / #128) and blocked `confirm_win_leave`'s
        zero-skew precondition. The second request is the real
        `QuitMissionRequested` player command a player sends to confirm the leave
        prompt; the engine sets `quit_won` and its own mission phase returns
        `LevelSucceeded`. No `/mission-result` is used, so the debriefing is the
        one a scripted win reaches.
        """
        # One host-issued command, replicated to every seat at one frame: the
        # host is the session authority for a mission end, and the engine refuses
        # a client's copy. Both seats then freeze on the same frame, so the leave
        # confirmation posts at zero skew instead of racing a per-seat win.
        self.post(peer, "script_win", "/command", "HarnessScriptedWin",
                  "scripted victory engine command")
        self.confirm_win_leave(peer, "script_win_leave")

    def resolve(self):
        """Press the debriefing button whose page a seat is actually showing.

        `/state.presentation` publishes the exact `ModalKind` the terminal flow
        validates a dismissal against, so the runner never invents the text
        index. The dismissal travels on the step endpoint, which is the one
        surface that queues a terminal decision — a client's is forwarded to the
        host, exactly as the keyboard would forward it.

        A press that loses the race to the session's own decision is not a
        failed row: the page it names is already gone, the step's promise is
        answered, and the evidence says so.

        The list is a sequence, not a set: a step whose seat has no page yet
        holds every later one. Rows depend on that — the host's decision ends
        the page on every seat, so a client's answer only exists if it is
        pressed while the page is still the session's open question.
        """
        if not self.resolves:
            return
        waiting = []
        for step in list(self.resolves):
            if not any(peer.seat == step["peer"] for peer in self.peers):
                continue
            peer = self.peer(step["peer"])
            presentation = (self.latest.get(peer.seat) or {}).get("presentation")
            if presentation and peer.alive():
                body = {
                    "n": 1,
                    "auto_dismiss": False,
                    "synchronized_multiplayer": True,
                    "dismissals": [{"kind": presentation["kind"], "result": step["result"]}],
                }
                description = f"terminal dismissal {step['result']}"
                reply = self.answer(peer, "/step-forward", body, description)
                if dismissal_has_no_page(reply):
                    self.events.event("resolve_answered_by_session", peer=peer.name,
                                      why="the decision closed the page before the press landed",
                                      reply=reply)
                    self.resolves.remove(step)
                    self.last_fault_at = time.monotonic()
                    continue
                if not isinstance(reply, dict) or "error" in reply:
                    raise RuntimeError(f"{peer.name}: /step-forward refused {description}: {reply}")
                self.events.event("resolve", peer=peer.name, request=body, reply=reply)
                action = self.expanded.get("terminal")
                if action:
                    facts = (self.latest.get(0) or {}).get("campaign") or {}
                    self.terminal_pending.append({
                        "mission_index": facts.get("current_mission"),
                        "action": action,
                        "pressed_by": peer.seat,
                        "pressed_at": time.monotonic(),
                        "budget_s": TERMINAL_SETTLE_BUDGET_S,
                    })
                self.resolves.remove(step)
                self.last_fault_at = time.monotonic()
                continue
            if peer.seat in self.pages_seen:
                # The session answered this seat's page before the runner could
                # press it (the host's decision closes every seat's copy); that
                # is the same promise, and pressing a page that is gone is not.
                self.events.event("resolve_answered_by_session", peer=peer.name,
                                  why="the page was already gone at the next sample")
                self.resolves.remove(step)
                continue
            waiting.append(peer.name)
            break
        if waiting and not self.faults and (
                time.monotonic() - self.last_fault_at > BARRIER_DEADLINE_S):
            raise ScenarioDeadline(
                "no page appeared for " + ", ".join(waiting)
                + f" within {BARRIER_DEADLINE_S}s of the last fault, so it cannot be resolved")

    # ── imperative campaign walk ────────────────────────────────────────

    def walk_decision_ready(self, state, step):
        """Act only at a decision, never inside a mission rebuild.

        A committed choice leaves the host on Sherwood with `next_mission_idx`
        set until the game rebuilds the mission; a debriefing answer leaves a
        campaign-exit snapshot to commit. In both windows the published facts
        look like a mission that could be ended, so acting then would end a
        mission that has not started. A decision is ready when a page is up, a
        choice is awaiting, or a *new* mission index is running (HQ excluded).

        An end_mission step also waits for aligned cursors: a rejoin fault (H40)
        is staged by the live mission index and may only fire once cursors align
        mid-mission, and ending at frame 0 while the guest is still ahead of the
        rebuild would consume that window before the fault ever becomes due.
        """
        # An accepted press retains a local decision until the game publishes
        # it (the same bound a terminal row uses). Re-stepping inside that
        # window is refused by the game and loses the row before any assertion
        # is judged; wait for `settle_terminals` instead (D25's regression).
        if self.terminal_pending:
            return False
        if step["action"] in ("answer_page", "choose_next", "done"):
            return True
        campaign = state.get("campaign") or {}
        index = campaign.get("current_mission")
        ready = (isinstance(index, int) and index != campaign_hq_index(campaign)
                 and index != self.walk_last_idx)
        if not ready:
            return False
        # Let mission-index faults (rejoin) fire on the first aligned tick.
        # The gate only applies when the run tracks live peers; unit stubs that
        # construct a bare ScenarioRun keep the structural index check only.
        if step["action"] == "end_mission":
            if getattr(self, "peers", None):
                return self.cursors_aligned(max_skew=1)
        return True

    def walk_act(self, state, step, host):
        """Issue the one HTTP request the current decision calls for."""
        action = step["action"]
        if action == "end_mission":
            # The walk ends a mission at an arbitrary published index. The
            # host's result and the leave echo are replicated commands; if the
            # client is frames ahead they become late inputs and its rollback
            # can diverge from the host's forward tick (D24's frame-175
            # sequence/order churn). Join the cursors before injecting them.
            self.wait_for_cursors(f"end mission {step['result']} in the campaign walk")
            self.post(host, "mission_result", "/mission-result",
                      {"result": step["result"]}, f"campaign walk end {step['result']}")
            if step["result"] == "won":
                self.confirm_win_leave(host, "walk_result_leave")
        elif action == "answer_page":
            body = {
                "n": 1,
                "auto_dismiss": False,
                "synchronized_multiplayer": True,
                "dismissals": [{"kind": step["kind"], "result": step["result"]}],
            }
            description = f"campaign walk dismissal {step['result']}"
            # The debriefing is shared: one seat's step queues a vote and the
            # game waits for every other seat's acknowledgement (D28). Press
            # each live seat that shows this page (or whose page the session
            # already answered), polling briefly while a live seat has not yet
            # published its page (including a null-frame mission rebuild, H39,
            # or a sample that arrives just after the host's, H40).
            #
            # The wait is per decision: `debriefing_pages_seen` is a global
            # ever-seen set, so by a campaign's second debriefing it already
            # holds every seat. Gating on it would skip the wait and press only
            # the host, whose sample lands first, leaving both seats on the page
            # until the settle deadline (H39 mission 30). A live seat with no
            # page is waited for; a dead seat is not.
            pending_seats = [
                seat_peer for seat_peer in self.peers
                if seat_peer.alive()
                and not (self.latest.get(seat_peer.seat) or {}).get("presentation")
            ]
            deadline = time.monotonic() + TERMINAL_SETTLE_BUDGET_S
            while pending_seats and time.monotonic() < deadline:
                self.poll()
                pending_seats = [
                    seat_peer for seat_peer in pending_seats
                    if seat_peer.alive()
                    and not (self.latest.get(seat_peer.seat) or {}).get("presentation")
                ]
                if pending_seats:
                    time.sleep(0.1)
            accepted = []
            for seat_peer in self.peers:
                presentation = (self.latest.get(seat_peer.seat) or {}).get("presentation")
                if not presentation or not seat_peer.alive():
                    continue
                if presentation.get("kind") != step["kind"]:
                    continue
                reply = self.answer(seat_peer, "/step-forward", body, description)
                if dismissal_has_no_page(reply):
                    # The session closed this seat's copy before the press
                    # landed: that is the same answer, not a failed row.
                    self.events.event("walk_answered_by_session", peer=seat_peer.name,
                                      reply=reply)
                    continue
                if not isinstance(reply, dict) or "error" in reply:
                    raise RuntimeError(
                        f"{seat_peer.name}: /step-forward refused {description}: {reply}")
                self.events.event("walk_answer", peer=seat_peer.name, request=body, reply=reply)
                accepted.append(seat_peer)
            if accepted:
                # The press was accepted, not settled. Hold one bounded wait
                # for the shared page, so the walk loop cannot post another
                # dismissal while any seat still shows the decision. The
                # pending carries the page kind, result and pressed seats so
                # `settle_terminals` can press a seat whose page appears
                # during the settle (H39 mission 24) instead of only
                # observing it to the deadline.
                facts = (self.latest.get(host.seat) or {}).get("campaign") or {}
                self.terminal_pending.append({
                    "mission_index": facts.get("current_mission"),
                    "action": "walk-answer",
                    "pressed_by": host.seat,
                    "pressed_at": time.monotonic(),
                    "budget_s": TERMINAL_SETTLE_BUDGET_S,
                    "kind": step["kind"],
                    "result": step["result"],
                    "pressed_seats": sorted(peer.seat for peer in accepted),
                })
        elif action == "choose_next":
            self.commit_choice(state, step, host)
        else:
            raise Unprovable(f"campaign walk cannot perform {action!r}")

    def await_deployment_admission(self, state, index, host):
        """Bounded `/state` readback that deployment was admitted at the HQ.

        The three posts are acknowledged one by one, but the game publishes no
        startup-message or blazon-mode field on `/state` or `/events`, and the
        driver may not read `/engine-dump` or log text. The honest observation is
        the HQ's own campaign facts: within the bound the host must still be on
        the map it committed from with the chosen mission published in
        `next_mission_idx`, or already past the HQ with that mission current.
        Neither arm sets `entered_idx` — only `note_entered_missions` binds an
        entry from a published field mission. This pins admission, not the
        frame grouping the UI's staged commands have; that stays a process-proof
        question.

        Returns `(sample, at_hq)`: `at_hq` is true while the host is still on
        the map with the chosen mission only published as `next_mission_idx`,
        which is the window where the HUD StartMission control is the exit.
        """
        hq_map = state.get("map")
        deadline = time.monotonic() + DEPLOYMENT_READBACK_S
        # This deployment window is a new held surface: the dismissal budget
        # belongs to the surface, not the run, and an earlier HQ visit may
        # already have spent it. Re-arm the same counters keep_moving spends.
        # keep_moving is the one press source here (poll runs it), so a held
        # popup gets a single bounded Return per iteration instead of two
        # press loops racing in the same iteration.
        self.dismissals = 0
        self.hq_dismissals = 0
        while time.monotonic() < deadline:
            # Keep the normal sampling and surface-dismissal loop running: a
            # synchronized HQ story popup holds frame 0 until every seat
            # answers it, and the flushed deploy commands cannot execute while
            # the frame is held. This blocking readback must not be the one
            # place the driver stops pressing surfaces.
            self.poll()
            sample = self.answer(host, "/state", None, "campaign deployment readback")
            if isinstance(sample, dict):
                facts = sample.get("campaign") or {}
                at_hq = (sample.get("map") == hq_map
                         and facts.get("next_mission_idx") == index)
                deployed = (facts.get("current_mission") == index
                            and facts.get("next_mission_idx") is None)
                if at_hq or deployed:
                    self.events.event("campaign_deployment_admitted", peer=host.name,
                                      mission_idx=index, frame=sample.get("frame"),
                                      map=sample.get("map"),
                                      current_mission=facts.get("current_mission"),
                                      next_mission_idx=facts.get("next_mission_idx"),
                                      at_hq=at_hq)
                    return sample, at_hq
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"no HQ deployment admission for mission {index} in /state within "
            f"{DEPLOYMENT_READBACK_S}s")

    def hq_surface(self, host, description):
        """The Sherwood HUD block `/host-debug` publishes for this host."""
        reply = self.answer(host, "/host-debug", None, description)
        if not isinstance(reply, dict):
            raise RuntimeError(f"{host.name}: /host-debug {description} returned {reply!r}")
        return reply.get("sherwood_hud")

    def blazon_pseudo_facts(self, host, index):
        """The committed mission's blazon-event facts from `/host-debug`.

        A Pseudo mission (mission 2, "Defend Lincoln") is a blazon campaign
        event, not a playable launch: it has no level file and a zero
        beam-me quota, so the Sherwood zone can never admit a team into it
        and the normal StartMission gate (`mission_requirements_met`) can
        never open. `sherwood_deployment` publishes every fact the HUD
        blazon branch needs — `mission_type`, the blazon threshold, the
        campaign's current blazon value, and both conversion predicates —
        read straight from the mission profile and campaign values, never
        recomputed by the driver. Returns the deployment dict only when it
        names this mission as a Pseudo and every blazon fact is well-typed;
        any partial or mismatched payload returns `None`. A payload that
        names this mission as a Pseudo but is otherwise partial is NOT a
        playable mission either — `commit_choice` treats that case as
        fail-closed (see `pseudo_payload_incomplete`) instead of falling
        through to the playable path that hung H39/H40.
        """
        surface = self.hq_surface(host, "HQ pseudo blazon facts")
        deployment = surface.get("deployment") if isinstance(surface, dict) else None
        if not isinstance(deployment, dict) or deployment.get("mission_idx") != index:
            return None
        if deployment.get("mission_type") != "Pseudo" \
                or deployment.get("is_pseudo") is not True:
            return None
        needed = deployment.get("blazons_to_win")
        current = deployment.get("blazons_current")
        for value in (needed, current):
            if not isinstance(value, int) or isinstance(value, bool) or value < 0:
                return None
        for flag in ("can_convert_merry_men", "can_convert_money",
                     "can_convert_mission"):
            if not isinstance(deployment.get(flag), bool):
                return None
        return deployment

    def pseudo_payload_incomplete(self, host, index):
        """Whether `/host-debug` names this mission a Pseudo, incompletely.

        The fail-closed half of `blazon_pseudo_facts`: the deployment names
        this mission and says Pseudo (`mission_type`/`is_pseudo`), but the
        blazon facts are missing or ill-typed, so `blazon_pseudo_facts`
        returned `None`. A Pseudo with partial facts is still a Pseudo —
        routing it to the playable deploy would hang exactly as H39/H40
        did — so `commit_choice` raises before any post on this answer.
        A payload that does not name a Pseudo at all returns `False` and
        the playable path proceeds untouched.
        """
        surface = self.hq_surface(host, "HQ pseudo payload completeness")
        deployment = surface.get("deployment") if isinstance(surface, dict) else None
        if not isinstance(deployment, dict) \
                or deployment.get("mission_idx") != index:
            return False
        return deployment.get("mission_type") == "Pseudo" \
            or deployment.get("is_pseudo") is True

    def compose_hq_mission_team(self, host, index):
        """Select the men the chosen mission needs, as a player reads its icons.

        The Sherwood script admits an arriving PC into the mission team while
        it is below the committed mission's beam-me quota, and the HUD offers
        StartMission only once that team satisfies the mission's required
        characters and actions. The requirements and the PC roster are read
        from `/host-debug`; the selection is the same replicated player
        command the portrait bar sends, and the deployment message that walks
        the men into the zone is posted right after the commit.

        A Pseudo blazon event is composed differently: there is no team to
        admit (quota 0), so the driver selects the gang's convertible
        peasants — the men a player would send to the blazon altar — instead
        of chasing beam-me slots that can never fill.

        Only host-controllable PCs can ever arrive: the msg-1000 walk reads
        the host seat's selection (`seats[0]`), and under Assigned control
        the host's `SelectPc` for a PC assigned to another seat is rejected
        by `coop_can_select`. Under Exclusive control a PC is selectable
        unless another active seat currently holds it — and a peer seat
        holds its `assigned_character` from co-op party construction
        (`initialize_coop_party` seeds each seat's selection with its
        assigned PC), while the published `selected` flag follows the
        host seat only. A peer-owned required PC under Exclusive is
        therefore unprovable: the host's select may be rejected, so it
        fails loudly here exactly as under Assigned instead of hanging
        on StartMission. A requirement only a PC the host cannot select
        can satisfy is uncomposable by any driver-side select — record
        it and fail before deploying instead of hanging (H40 mission
        22: PC 66 was seat 1's coop-assigned PC). The published surface
        is the driver's only proof of selectability: an absent or
        unknown `control` (an older or partial payload), or — under
        Assigned — a candidate with no well-typed `owning_seat`, fails
        loudly before any post rather than silently staffing as Shared
        and reintroducing the H40 hang. Shared is the only control
        that restricts nothing.
        """
        surface = self.hq_surface(host, "HQ team composition")
        deployment = surface.get("deployment") if isinstance(surface, dict) else None
        if not isinstance(deployment, dict) or deployment.get("mission_idx") != index:
            return
        # Log the full deployment surface at compose time: the admitted
        # team and each candidate's owning seat are exactly what a stalled
        # walk would otherwise have to reconstruct from logs.
        self.events.event("hq_deployment_surface", peer=host.name,
                          mission_idx=index, deployment=deployment)
        # The candidates are published with a bare numeric `pc_id` (the
        # entity-table index a `SelectPc` command echoes back as
        # `{"Pc": N}`); a candidate without one cannot be selected, so
        # drop it and say so rather than silently staffing nothing.
        candidates = []
        for candidate in deployment.get("candidates") or []:
            if isinstance(candidate, dict) and isinstance(candidate.get("pc_id"), int) \
                    and not isinstance(candidate.get("pc_id"), bool):
                candidates.append(candidate)
            else:
                self.events.event("hq_candidate_without_pc_id", peer=host.name,
                                  mission_idx=index, candidate=candidate)
        control = deployment.get("control")
        host_seat = host.seat if isinstance(getattr(host, "seat", None), int) \
            and not isinstance(getattr(host, "seat", None), bool) else 0
        known_controls = ("Shared", "Exclusive", "Assigned")
        if control not in known_controls:
            self.events.event(
                "hq_deployment_control_unknown", peer=host.name,
                mission_idx=index, control=control)
            raise ScenarioDeadline(
                f"{host.name}: mission {index} deployment publishes no known "
                f"coop control ({control!r}); the host cannot prove which "
                f"PCs it may select, so composing blind would reintroduce "
                f"the H40 stall — failing before any select is posted")
        if control == "Assigned":
            for candidate in candidates:
                owner = candidate.get("owning_seat")
                if not isinstance(owner, int) or isinstance(owner, bool):
                    self.events.event(
                        "hq_deployment_owning_seat_unproven",
                        peer=host.name, mission_idx=index,
                        pc_id=candidate["pc_id"], owning_seat=owner)
                    raise ScenarioDeadline(
                        f"{host.name}: mission {index} candidate PC "
                        f"{candidate['pc_id']} publishes no well-typed "
                        f"owning_seat ({owner!r}) under Assigned control; "
                        f"the host cannot prove it may select that PC, so "
                        f"composing blind would reintroduce the H40 stall "
                        f"— failing before any select is posted")

        def selectable(candidate):
            """Whether the host seat can select this candidate right now.

            Mirrors `coop_can_select`: Shared admits every PC; Assigned
            admits only the seat's `assigned_character` (proven above);
            Exclusive admits a PC unless another active seat currently
            holds it. The published `selected` flag follows the host
            seat only, so it cannot prove a peer seat unheld — and
            `initialize_coop_party` seeds every peer seat's selection
            with its assigned PC. A peer-owned PC under Exclusive is
            therefore treated as not host-selectable: if it is the only
            satisfier of a requirement the composition fails loudly
            (see the requirement loop), and it is never quota filler.
            """
            if control == "Shared":
                return True
            owner = candidate.get("owning_seat")
            if not isinstance(owner, int) or isinstance(owner, bool):
                # Exclusive (Assigned was proven well-typed above): an
                # unowned PC is held by no seat, so Exclusive admits it.
                return control == "Exclusive"
            return owner == host_seat

        is_pseudo = deployment.get("is_pseudo") is True
        required = [] if is_pseudo else (
            [f"character={profile}"
             for profile in deployment.get("required_characters") or []]
            + [f"action={action}"
               for action in deployment.get("required_actions") or []]
        )
        chosen = []
        chosen_set = set()
        covered = set()
        for requirement in required:
            kind, _, value = requirement.partition("=")
            key = f"{kind}:{value}"
            if key in covered:
                continue
            for candidate in candidates:
                if key in (candidate.get("satisfies") or []) \
                        and candidate["pc_id"] not in chosen_set \
                        and selectable(candidate):
                    chosen.append(candidate["pc_id"])
                    chosen_set.add(candidate["pc_id"])
                    covered.update(candidate.get("satisfies") or [])
                    break
            else:
                # No host-selectable satisfier. If a PC the host cannot
                # select does satisfy it, no driver-side select can admit
                # that PC: under Assigned the host's select is rejected;
                # under Exclusive a peer-owned PC is held by its seat
                # from party construction (the host-seat `selected` flag
                # cannot prove it unheld); and the peer's selection never
                # reaches the host-seat walk. Name it and fail before
                # deploying rather than hanging. The event and message
                # distinguish a peer-owned satisfier from one no seat
                # owns, so an `owning_seat` of null is never mislabelled.
                blocked = [candidate for candidate in candidates
                           if key in (candidate.get("satisfies") or [])
                           and not selectable(candidate)]
                if control in ("Assigned", "Exclusive") and blocked:
                    owner = blocked[0].get("owning_seat")
                    labelled = "peer_owned" if isinstance(owner, int) \
                        and not isinstance(owner, bool) else "unowned"
                    labelled_text = "peer-owned" if labelled == "peer_owned" \
                        else "unowned"
                    self.events.event(
                        f"hq_team_requirement_{labelled}_only",
                        peer=host.name, mission_idx=index,
                        requirement=requirement, owning_seat=owner,
                        pc_ids=[candidate["pc_id"] for candidate in blocked])
                    raise ScenarioDeadline(
                        f"{host.name}: mission {index} requirement {requirement} is "
                        f"only satisfiable by {labelled_text} PC(s) "
                        f"{[candidate['pc_id'] for candidate in blocked]} "
                        f"(owning seat {owner}) under {control} control; the host "
                        f"cannot select them and the deployment walk reads only "
                        f"the host seat's selection, so StartMission could "
                        f"never enable")
                self.events.event("hq_team_requirement_unavailable", peer=host.name,
                                  mission_idx=index, requirement=requirement)
        quota = deployment.get("beam_mes")
        quota = max(quota if isinstance(quota, int) else 0, len(chosen))
        if is_pseudo:
            # A Pseudo has no beam-me slots to fill: the men it needs are
            # the gang's convertible peasants, selected so the HUD's
            # men-to-blazon conversion has a team to convert. /host-debug
            # publishes that roster directly (`convertible_pc_ids`, the
            # non-VIP gang members in roster order); composing from it —
            # rather than required-character satisfiers and quota filler —
            # is what a player picking the ConvertPeasants button does.
            convertible = deployment.get("convertible_pc_ids")
            if not isinstance(convertible, list):
                self.events.event("hq_pseudo_convertible_unpublished",
                                  peer=host.name, mission_idx=index)
                raise ScenarioDeadline(
                    f"{host.name}: mission {index} is a Pseudo blazon event "
                    f"but /host-debug published no convertible-peasant "
                    f"roster, so the driver cannot compose the conversion "
                    f"team — failing before any select is posted")
            by_pc_id = {candidate["pc_id"]: candidate for candidate in candidates}
            for pc_id in convertible:
                if isinstance(pc_id, int) and not isinstance(pc_id, bool) \
                        and pc_id not in chosen_set:
                    candidate = by_pc_id.get(pc_id)
                    if candidate is None or not selectable(candidate):
                        self.events.event("hq_pseudo_convertible_unselectable",
                                          peer=host.name, mission_idx=index,
                                          pc_id=pc_id)
                        raise ScenarioDeadline(
                            f"{host.name}: mission {index} is a Pseudo, but "
                            f"convertible PC {pc_id} is not host-selectable "
                            f"under {control} control; the conversion team "
                            f"would be short before any select is posted")
                    chosen.append(pc_id)
                    chosen_set.add(pc_id)
            self.events.event("hq_pseudo_team_composed", peer=host.name,
                              mission_idx=index, pc_ids=list(chosen),
                              convertible=list(convertible))
        if not is_pseudo:
            for candidate in candidates:
                if len(chosen) >= quota:
                    break
                if candidate["pc_id"] not in chosen_set and selectable(candidate):
                    chosen.append(candidate["pc_id"])
                    chosen_set.add(candidate["pc_id"])
        if not chosen:
            return

        def post_select(pc_id):
            self.post(host, "hq_select", "/command",
                      {"SelectPc": {"pc_id": {"Pc": pc_id}, "append": True}},
                      f"HQ team select {pc_id}")

        self.post(host, "hq_unselect", "/command", "UnselectAllPcs",
                  "HQ team unselect")
        for pc_id in chosen:
            post_select(pc_id)
        # Proof-read the selection the walk will read. A posted `SelectPc`
        # is NOT proof the PC is held in `seats[0].selection`, and an
        # immediate same-batch readback is NOT proof it was rejected: a
        # replicated `SelectPc` is stamped for
        # `max(now, origin) + INPUT_DELAY_FRAMES` (2,
        # robin_engine::multiplayer) and applied in the pre-tick drain at
        # exactly that frame; `/host-debug` drains post-tick, so the
        # earliest true `selected` readback is snapshot frame >
        # post_frame + INPUT_DELAY_FRAMES. Commands posted before
        # BeginSim are deferred and flushed at gate-open with a fresh
        # origin, so nothing can hold while admission is still waiting.
        # H39 mission 22 (frame 0 throughout, 0 frames between posts and
        # proof reads): Robin PC 51 passed instantly because it was
        # pre-selected; the proof loop then read PC 20 before its target
        # frame, declared it failed, read PC 70 the same way, and raised
        # before Tie was ever proof-checked — a race, not a reject. So
        # proof-reading is frame-aware: after posting a satisfier, poll
        # until admission is `running` AND the `/state` frame is past the
        # application window, and return True the moment the PC is seen
        # held there. But the window opening is only the earliest truthful
        # readback, not proof of rejection: case-H40-f89d7b012044 mission
        # 22 posted PC20's select ok at 176.474 and the proof judged a
        # genuine reject at window-open + one settled re-read (177.405,
        # two settled reads) — yet the same select held in the 178.091
        # deploy team list, i.e. its apply landed after the proof had
        # already moved on to PC65. A first window-open read that misses
        # the PC is therefore never a reject verdict: the poll keeps
        # running until `HQ_SELECTION_PROOF_WINDOW_S` expires, re-posts
        # the select once partway (a post can be eaten by a session
        # transition — the Pseudo path below already re-posts for
        # exactly that — while the re-post rebases the application
        # target), and only at the deadline calls a still-unheld PC a
        # genuine reject (the engine refuses a PC `is_pc_selectable`
        # rejects — inactive, dead, unconscious, ... — which the command
        # reply does not distinguish): try the next satisfier, and fail
        # before deploying when none holds.
        # Admissions under which a posted select can be applied on a sim
        # tick: `running` once BeginSim has opened the gate, and
        # `not_required` when there is no mission transport to gate it
        # (single-player). A `waiting_for_start` / host-waiting phase
        # defers the post to gate-open; any other published admission is
        # unknown to this proof and never opens the window.
        OPEN_ADMISSIONS = ("running", "not_required")

        def host_frame_and_admission():
            sample = self.answer(host, "/state", None,
                                 "HQ team selection proof frame")
            if not isinstance(sample, dict):
                return None, None
            multiplayer = sample.get("multiplayer") or {}
            admission = multiplayer.get("admission") if isinstance(
                multiplayer, dict) else None
            return sample.get("frame"), admission

        def applied_window_open(post_frame, frame, admission):
            """Whether `frame` is past the select's application target.

            The +INPUT_DELAY_FRAMES margin applies in every admission
            shape: the target is stamped at post-processing, and
            `/host-debug` drains post-tick, so the earliest truthful
            readback is a snapshot strictly past post + delay.
            """
            return (admission in OPEN_ADMISSIONS
                    and isinstance(frame, int)
                    and isinstance(post_frame, int)
                    and frame > post_frame + INPUT_DELAY_FRAMES)

        def held_after_application(pc_id, post_frame):
            """Poll until the PC is held, the deadline judging rejection.

            `post_frame` is rebased at the first poll that observes an
            open admission: a select posted before the gate opened is
            deferred and re-stamped with a fresh origin at gate-open
            (`holds_start_commands` flush), so the target is
            flush_frame + INPUT_DELAY_FRAMES, not the pre-gate frame —
            and a snapshot-frame jump at gate-open must not open the
            window instantly. Past the application window the poll
            returns True the moment the PC reads held; a window-open
            read that still misses it is never a reject verdict (the
            H40 mission-22 transient above: the apply landed after two
            settled window-open reads), so the poll keeps running until
            [`HQ_SELECTION_PROOF_WINDOW_S`] expires. Partway through —
            once, and only while the PC is still unheld after the first
            window-open reads — the select is re-posted: a post eaten
            by a session transition is indistinguishable from a slow
            apply, and the re-post rebases `post_frame` so the new
            target is measured from the re-post. A re-post before the
            window first opens is not spent: a pre-gate post is
            deferred, not eaten, and the gate-open rebase already
            covers it. At the deadline a still-unheld PC is a genuine
            reject (frame never advanced, gate never opened, or the
            engine refuses a PC `is_pc_selectable` rejects on every
            apply): the timeout event names the last frame and
            admission and the caller tries the next satisfier — never
            an infinite poll, never an accept without proof. A frame
            held by a synchronized popup is driven through
            `dismiss_held_surface` like every other HQ readback, so the
            poll can clear the surface instead of burning the bound.
            """
            started = time.monotonic()
            deadline = started + HQ_SELECTION_PROOF_WINDOW_S
            repost_at = started + HQ_SELECTION_PROOF_WINDOW_S / 2
            reposted = False
            rebased = post_frame is None
            held_surface = (None, time.monotonic())
            dismissals = 0
            while True:
                frame, admission = host_frame_and_admission()
                if admission in OPEN_ADMISSIONS and not rebased:
                    # First open poll: the deferred flush (if any)
                    # re-stamps the target from this frame, so the
                    # window is measured from here, never from a
                    # pre-gate frame a resync jump has left behind.
                    post_frame = frame
                    rebased = True
                held_surface, dismissals = self.dismiss_held_surface(
                    frame, admission, held_surface, dismissals,
                    HQ_DISMISSAL_BUDGET, "hq_selection_proof_dismissed")
                proof_surface = self.hq_surface(
                    host, "HQ team selection proof")
                proof_deployment = (proof_surface.get("deployment")
                                    if isinstance(proof_surface, dict)
                                    else None)
                held = set()
                if isinstance(proof_deployment, dict):
                    held = {candidate["pc_id"]
                            for candidate in proof_deployment.get(
                                "candidates") or []
                            if isinstance(candidate, dict)
                            and isinstance(candidate.get("pc_id"), int)
                            and not isinstance(candidate.get("pc_id"), bool)
                            and candidate.get("selected") is True}
                if applied_window_open(post_frame, frame, admission):
                    if pc_id in held:
                        return True
                    # The window has passed and this readback could
                    # truthfully show the PC held, but a settle-read
                    # absent here is not a reject verdict: the engine
                    # apply can land after it (case-H40-f89d7b012044).
                    # Keep polling to the deadline; the half-way
                    # re-post below covers a post the session
                    # transition ate.
                if time.monotonic() >= deadline:
                    self.events.event(
                        "hq_selection_proof_window_timed_out",
                        peer=host.name, mission_idx=index,
                        pc_ids=[pc_id], post_frame=post_frame,
                        frame=frame, admission=admission)
                    return False
                if not reposted and time.monotonic() >= repost_at \
                        and applied_window_open(post_frame, frame, admission):
                    # The one partway re-post, spent only once the
                    # window has opened and the PC is still unheld
                    # (the held case returned above): a pre-gate post
                    # is deferred by the gate, not eaten, so no re-post
                    # is burned before the window ever opens.
                    reposted = True
                    self.events.event(
                        "hq_selection_proof_select_reposted",
                        peer=host.name, mission_idx=index,
                        pc_ids=[pc_id])
                    post_select(pc_id)
                    repost_frame, _repost_admission = (
                        host_frame_and_admission())
                    if isinstance(repost_frame, int) \
                            and not isinstance(repost_frame, bool):
                        # The re-post's target is stamped at its own
                        # post-processing, so the window is measured
                        # from this frame — the same post-post capture
                        # the caller uses for the burst post.
                        post_frame = repost_frame
                    continue
                time.sleep(0.1)

        for requirement in required:
            kind, _, value = requirement.partition("=")
            key = f"{kind}:{value}"
            satisfiers = [candidate["pc_id"] for candidate in candidates
                          if key in (candidate.get("satisfies") or [])
                          and selectable(candidate)]
            if not satisfiers:
                # No selectable satisfier exists; the requirement loop above
                # already recorded it unavailable (or raised for a blocked
                # satisfier). There is no posted select to proof.
                continue
            for pc_id in satisfiers:
                posted_now = pc_id not in chosen_set
                if posted_now:
                    post_select(pc_id)
                    chosen.append(pc_id)
                    chosen_set.add(pc_id)
                # Capture the frame AFTER posting: the engine stamps
                # the target at post-processing (`now` may have
                # advanced since any pre-post sample), so a pre-post
                # frame could open the window before the target and
                # false-reject. Post-post capture errs only late.
                post_frame, post_admission = host_frame_and_admission()
                if post_frame is None:
                    # No truthful window can be measured without a
                    # frame: never accept a PC as held without proof.
                    self.events.event(
                        "hq_selection_proof_frame_unavailable",
                        peer=host.name, mission_idx=index,
                        pc_ids=[pc_id], admission=post_admission)
                    raise ScenarioDeadline(
                        f"{host.name}: mission {index} requirement "
                        f"{requirement} cannot be proof-read: `/state` "
                        f"published no frame after posting PC {pc_id} "
                        f"(admission {post_admission!r}), so the host "
                        f"selection cannot be proved — failing before deploy")
                # A candidate already held from an earlier requirement's
                # post was applied in that post's window; re-proofing it
                # here polls its own fresh window from this frame.
                if held_after_application(pc_id, post_frame):
                    break
                self.events.event("hq_selection_proof_failed", peer=host.name,
                                  mission_idx=index, pc_ids=[pc_id],
                                  requirement=requirement)
            else:
                raise ScenarioDeadline(
                    f"{host.name}: mission {index} requirement {requirement} "
                    f"is not held in the host selection at the application "
                    f"proof deadline ({HQ_SELECTION_PROOF_WINDOW_S} s, "
                    f"admission running, frame past post + "
                    f"{INPUT_DELAY_FRAMES}): PC(s) {satisfiers} do not appear "
                    f"selected in the engine readback after the driver "
                    f"selected them, so the deployment walk would never "
                    f"admit a satisfier — failing before deploy")
        if is_pseudo:
            # A Pseudo has no required list, so the loop above proved
            # nothing — yet the burst above posted up to 30 selects, and a
            # burst fired while the previous mission's snapshot transition
            # is still in flight lands on the dying session: its channels
            # are replaced at install and `send_input` drops commands the
            # new session never sees, while the HTTP reply still says ok
            # (H39 at 92e2d80cb: 30 ok selects, then blazon-on + msg-1000
            # flushed into a session whose seat selection was empty, team []
            # forever). Proof the conversion team exactly like a required
            # satisfier: `held_after_application` polls to the proof
            # deadline and re-posts the select once partway (the re-post
            # lands in the live session), and fail before deploy if a
            # convertible still does not hold at the deadline — never
            # reach msg-1000 with an unproven selection.
            for pc_id in list(chosen):
                post_frame, post_admission = host_frame_and_admission()
                if post_frame is None:
                    self.events.event(
                        "hq_selection_proof_frame_unavailable",
                        peer=host.name, mission_idx=index,
                        pc_ids=[pc_id], admission=post_admission)
                    raise ScenarioDeadline(
                        f"{host.name}: Pseudo mission {index} conversion "
                        f"team cannot be proof-read: `/state` published no "
                        f"frame after posting PC {pc_id} (admission "
                        f"{post_admission!r}), so the host selection cannot "
                        f"be proved — failing before deploy")
                if held_after_application(pc_id, post_frame):
                    continue
                # Still unheld at the deadline even after the proof's
                # partway re-post: a genuine engine reject.
                raise ScenarioDeadline(
                    f"{host.name}: Pseudo mission {index} convertible "
                    f"PC {pc_id} is not held in the host selection "
                    f"at the application proof deadline "
                    f"({HQ_SELECTION_PROOF_WINDOW_S} s, frame past "
                    f"post + {INPUT_DELAY_FRAMES}): the men-to-blazon "
                    f"walk would read an empty selection and credit "
                    f"zero — failing before deploy")
        self.events.event("hq_mission_team_selected", peer=host.name,
                          mission_idx=index, pc_ids=chosen, required=required)

    def start_mission_from_hq(self, host, index):
        """Leave the HQ through the real Sherwood HUD StartMission control.

        The HQ script has no level-exit native: it only walks the selected PCs
        into the deployment zone. The one HQ exit is this HUD control, which
        serializes Sherwood and defers the multiplayer campaign exit. Its rect
        is read from `/host-debug` (the layout the game itself hit-tests),
        never recomputed here. The Yes/No confirmation is answered with Return
        (the Yes seal's shortcut) only after the debug surface reports the
        dialog owns input, and the chosen mission entering is the proof that
        the control, not the walk, left the HQ.
        """
        # The rail hides StartMission until the committed mission's
        # requirements are met by the deployed mission team, so wait for the
        # game's own gate rather than clicking a control that is not offered.
        # A synchronized HQ story popup can hold the frame while the party is
        # still walking, so drive the real windows on a stalled frame exactly
        # as the deployment readback does; a map that advances is never
        # peppered with Return.
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        held = (None, time.monotonic())
        dismissals = 0
        walk_deadline = time.monotonic() + HQ_SELECTION_PROOF_WINDOW_S
        while time.monotonic() < deadline:
            sample = self.answer(host, "/state", None, "StartMission readiness state")
            surface = self.hq_surface(host, "StartMission readiness")
            if isinstance(surface, dict) and surface.get("start_mission_enabled"):
                break
            # One walk had its chance (~110 frames to the zone). If the
            # gate is still closed past that window with the team short,
            # the walk was eaten (speech-gather interrupt, H39 mission
            # 23: team 3 of 4, required PC selected but never admitted).
            # Re-post msg-1000 boundedly exactly as a player re-presses
            # GoToExit and as the Pseudo path re-posts. Cursor-aligned
            # first: the walk is a replicated post.
            if isinstance(surface, dict) and time.monotonic() >= walk_deadline:
                deployment = surface.get("deployment")
                team = (deployment.get("mission_team_indices")
                        if isinstance(deployment, dict) else None)
                beam = (deployment.get("beam_mes")
                        if isinstance(deployment, dict) else None)
                short = (isinstance(team, list) and isinstance(beam, int)
                         and not isinstance(beam, bool) and len(team) < beam)
                if short:
                    self.wait_for_cursors(
                        f"re-post deployment walk for mission {index}",
                        allow_peer_lag=True)
                    self.post(host, "walk_deploy", "/command",
                              {"DispatchStartupMessage": {"msg": 1000,
                                                          "arg1": 0, "arg2": 0}},
                              f"campaign walk deploy re-post {index}")
                    self.events.event("hq_deployment_reposted", peer=host.name,
                                      mission_idx=index,
                                      admitted=list(team))
                    walk_deadline = (time.monotonic()
                                     + HQ_SELECTION_PROOF_WINDOW_S)
            frame = sample.get("frame") if isinstance(sample, dict) else None
            admission = ((sample or {}).get("multiplayer") or {}).get("admission")
            held, dismissals = self.dismiss_held_surface(
                frame, admission, held, dismissals, HQ_DISMISSAL_BUDGET,
                "hq_start_readiness_dismissed")
            time.sleep(0.1)
        else:
            # Log the final HUD surface on the readiness deadline: the
            # admitted team and the gate state are what distinguish a
            # peer-owned satisfier (H40 mission 22) from a slow walk.
            self.events.event("hq_start_readiness_surface", peer=host.name,
                              mission_idx=index, surface=surface)
            raise ScenarioDeadline(
                f"{host.name}: StartMission never became enabled at the HQ")
        rect = surface.get("start_mission") if isinstance(surface, dict) else None
        if (not isinstance(rect, dict)
                or not isinstance(rect.get("w"), int) or rect["w"] <= 0
                or not isinstance(rect.get("h"), int) or rect["h"] <= 0):
            raise RuntimeError(
                f"{host.name}: /host-debug published no usable StartMission rect: {surface!r}")
        point = (rect["x"] + rect["w"] // 2, rect["y"] + rect["h"] // 2)
        # One press can be consumed without opening the dialog: the
        # hourglass temp-disable (`is_pc_guarded`) closes the click gate
        # for the exact frame the press lands on, and the rail then claims
        # the pixels instead of activating the control. The readiness
        # readback above cannot promise the gate stays open until the
        # press frame. Re-press boundedly while the surface still offers
        # the control enabled and no confirmation owns input — the same
        # bounded re-post discipline the Pseudo deployment walk uses.
        # A press that opens the dialog is never repeated: the loop exits
        # on `confirmation == "start_mission"` before any further click.
        click_deadline = time.monotonic() + BARRIER_DEADLINE_S
        clicks = 0
        while True:
            input_worker.client_xtest_click(host.display, point[0], point[1], self.run)
            clicks += 1
            self.events.event("hq_start_mission_clicked", peer=host.name,
                              rect=rect, point=list(point), attempt=clicks)
            confirm_deadline = time.monotonic() + HQ_SELECTION_PROOF_WINDOW_S
            while time.monotonic() < confirm_deadline:
                surface = self.hq_surface(host, "StartMission confirmation readback")
                if isinstance(surface, dict) and surface.get("confirmation") == "start_mission":
                    break
                time.sleep(0.1)
            else:
                surface = self.hq_surface(host, "StartMission re-click surface")
                if (isinstance(surface, dict)
                        and surface.get("start_mission_enabled")
                        and surface.get("input_blocker") in (
                            "campaign_map", "pseudo_debrief")
                        and time.monotonic() < click_deadline):
                    # The surface has reported the gate open across whole
                    # proof windows of presses, yet no confirmation ever
                    # owns input, and `/host-debug` now names the flow that
                    # owns the frame: the conversion confirmation reopened
                    # the campaign map, its pseudo-debrief timer then opened
                    # the PseudoDebrief page, and input collection is skipped
                    # while either is open, so no press reaches the rail
                    # while the mask stays enabled. The driver's direct
                    # commit bypassed the map UI, so nothing closed it.
                    # Close it the player's way, named by the blocker: the
                    # debriefing page advances on Return (Escape is inert
                    # there — Cancel is ignored), which acknowledges it and
                    # reopens the map; the map finishes on Escape → Quit,
                    # which returns to Sherwood with the commit standing.
                    # The overlay may open in walkable-hall mode, where the
                    # first Escape only leaves the hall (consumed, overlay
                    # stays up) and the second finishes it — send two, one
                    # per shape; once closed the presses are inert in
                    # Sherwood. Any other blocker fails fast below naming
                    # it, never by guessing presses. Bounded by the same
                    # deadline.
                    self.events.event("hq_start_mission_reclicked", peer=host.name,
                                      mission_idx=index, attempt=clicks,
                                      surface=surface)
                    if surface.get("input_blocker") == "pseudo_debrief":
                        input_worker.client_key(host.display, "Return", self.run)
                        self.events.event("hq_pseudo_debrief_dismissed", peer=host.name,
                                          mission_idx=index, attempt=clicks)
                        time.sleep(0.5)
                    input_worker.client_key(host.display, "Escape", self.run)
                    input_worker.client_key(host.display, "Escape", self.run)
                    self.events.event("hq_campaign_map_escape", peer=host.name,
                                      mission_idx=index, attempt=clicks)
                    time.sleep(0.5)
                    continue
                raise ScenarioDeadline(
                    f"{host.name}: the StartMission click opened no Yes/No "
                    f"confirmation after {clicks} press(es); last surface "
                    f"{surface!r}")
            break
        input_worker.client_key(host.display, "Return", self.run)
        self.events.event("hq_start_mission_confirmed", peer=host.name)
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        # The Return answers the Yes/No, but the HQ can still hold the frame
        # with a synchronized story popup announced around the press. The
        # deferred campaign exit is taken at a frame boundary, so a held frame
        # would never reach it; drive the real windows exactly as the
        # readiness readback does instead of only observing state.
        held = (None, time.monotonic())
        dismissals = 0
        while time.monotonic() < deadline:
            try:
                sample = self.answer(host, "/state", None, "StartMission entry readback")
            except RuntimeError:
                # The campaign exit retires the old mission's HTTP surface
                # before the replacement publishes its own: a refused read is
                # the transition, not a failed exit. A host that stays dead is
                # still bounded by the deadline below.
                time.sleep(0.1)
                continue
            facts = (sample or {}).get("campaign") or {}
            if facts.get("current_mission") == index and facts.get("next_mission_idx") is None:
                self.events.event("hq_start_mission_entered", peer=host.name,
                                  mission_idx=index, frame=sample.get("frame"))
                return
            admission = ((sample or {}).get("multiplayer") or {}).get("admission")
            held, dismissals = self.dismiss_held_surface(
                sample.get("frame"), admission, held, dismissals,
                HQ_DISMISSAL_BUDGET, "hq_start_entry_dismissed")
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"{host.name}: StartMission confirmation never entered mission {index}")

    def resolve_pseudo_from_hq(self, host, index):
        """Resolve a Pseudo blazon event through the real HUD conversion.

        A Pseudo never launches: `mission_requirements_met` is false for it
        forever (quota 0 admits nobody), so the playable StartMission path
        can only hang. The game's own resolution is the men-to-blazon
        branch: with conversion mode on, the HUD gate is
        `can_convert_merry_men_to_blazons(next)`, the StartMission click
        asks to convert, and confirming runs
        `CampaignConvertSelectedPeasantsToBlazons` over the selected team —
        crediting blazons and staying in Sherwood. When the campaign's
        blazon value reaches the profile's `number_of_blazons_to_win`,
        `try_consume_blazons_for_pseudo_in_sherwood` wins the event,
        subtracts the cost, and re-derives accessible missions.

        The driver repeats that real interaction, bounded, until `/state`
        proves the resolution: the pseudo gone from `accessible` (and
        `completed_mission_count` up by one). Shortfall is named, never
        hidden: unconvertible gang, insufficient blazons after conversion,
        or a gate that never opens all fail loudly with the published
        facts in the message. Nothing here fabricates entry — the proof is
        the game's own next `/state` sample.
        """
        facts = self.blazon_pseudo_facts(host, index)
        if facts is None:
            raise ScenarioDeadline(
                f"{host.name}: mission {index} was suggested as a Pseudo "
                f"blazon event, but /host-debug published no well-typed "
                f"blazon facts for it, so the driver cannot resolve it "
                f"honestly — failing instead of hanging on StartMission")
        self.events.event("hq_pseudo_resolution_started", peer=host.name,
                          mission_idx=index, deployment=facts)
        team = facts.get("convertible_pc_ids")
        if not isinstance(team, list) or not team:
            raise ScenarioDeadline(
                f"{host.name}: mission {index} is a Pseudo needing "
                f"{facts.get('blazons_to_win')} blazon(s) (current "
                f"{facts.get('blazons_current')}), but the gang has no "
                f"convertible peasants published; the men-to-blazon "
                f"conversion cannot field a team — failing before engage")
        if not facts.get("can_convert_merry_men"):
            raise ScenarioDeadline(
                f"{host.name}: mission {index} is a Pseudo the HUD refuses "
                f"to convert (can_convert_merry_men false: "
                f"blazons {facts.get('blazons_current')} of "
                f"{facts.get('blazons_to_win')} needed, gang peasants below "
                f"quotation) — failing instead of hanging on the closed "
                f"blazon gate")
        # The men-to-blazon HUD sequence, in UI order: turn conversion mode
        # on (the mission-description ConvertPeasants choice), walk the
        # selected men into the deployment zone, then the StartMission
        # click and its REALLY_CONVERT_PEASANTS confirmation.
        #
        # The walk is load-bearing. `compose_hq_mission_team` only sets
        # seat selection; the conversion credits from
        # `mission_team_indices` (team_size / quotation), which the
        # Sherwood script fills when a selected PC enters the zone in
        # blazon mode (`Zone_de_deployement\\.EnterZone` ->
        # `AddPCToMissionTeam`, no quota cap). `dispatch_sherwood_mission_choice`
        # sends no msg-1000 for a conversion choice because the player
        # sends it with the rail's GoToExit press — the driver must send
        # it too, or the team stays empty and the conversion credits
        # zero (H39 at 5ca6bd04c: 30 selected, team [], blazons 0).
        self.post(host, "walk_blazon_on", "/command",
                  {"SetMenToBlazonConversionMode": {"on": True}},
                  f"campaign walk blazon on {index}")
        # The game's own scripted scenes clear the seat selection shortly
        # after the commit/blazon state changes: the post-map Hourglass
        # plays a LockUser camera scene (saving then clearing selection,
        # restoring ~80 frames later), and entering blazon mode plays the
        # Robin-speech scene (`Select(0)` — unselect-all). Measured
        # in-engine at ab4c81516: a selection made before those posts is
        # gone ~25 frames later, so the msg-1000 below read an empty
        # selection and the zone admitted nobody (H39: 30 proof-held
        # selects, team [] forever). The HUD flow never hits this because
        # the player selects peasants only *after* conversion mode is on.
        # Mirror it: let the committed-state scenes settle, re-select any
        # convertible the scenes cleared, prove the team held, and only
        # then send the rail's deployment message.
        def selected_convertibles(surface):
            deployment = (surface.get("deployment")
                          if isinstance(surface, dict) else None)
            if not isinstance(deployment, dict):
                return None
            held = {candidate["pc_id"]
                    for candidate in deployment.get("candidates") or []
                    if isinstance(candidate, dict)
                    and isinstance(candidate.get("pc_id"), int)
                    and not isinstance(candidate.get("pc_id"), bool)
                    and candidate.get("selected") is True}
            return held & set(team)

        settle_deadline = time.monotonic() + BARRIER_DEADLINE_S
        settle_frame = None
        while time.monotonic() < settle_deadline:
            try:
                sample = self.answer(host, "/state", None,
                                     "Pseudo blazon settle state")
            except RuntimeError:
                # A refused read from a dead host will never recover:
                # fail fast naming the seat instead of burning the
                # whole settle window (the alive-but-stuck case keeps
                # its deadline).
                self.require_live("Pseudo blazon settle state")
                sample = None
            frame = sample.get("frame") if isinstance(sample, dict) else None
            if settle_frame is None and isinstance(frame, int):
                settle_frame = frame
            surface = self.hq_surface(host, "Pseudo blazon settle surface")
            held_now = selected_convertibles(surface)
            settled = (isinstance(frame, int) and isinstance(settle_frame, int)
                       and frame >= settle_frame + 120)
            if settled or held_now == set():
                break
            time.sleep(0.1)
        else:
            raise ScenarioDeadline(
                f"{host.name}: Pseudo mission {index} blazon-mode scenes "
                f"never settled after conversion mode turned on (frame "
                f"{settle_frame}); cannot re-select the conversion team "
                f"honestly — failing before deploy")
        self.events.event("hq_pseudo_blazon_settled", peer=host.name,
                          mission_idx=index, frame=frame)
        team_set = set(team)
        for round_no in range(3):
            surface = self.hq_surface(host, "Pseudo team re-selection")
            held_now = selected_convertibles(surface) or set()
            for pc_id in team:
                if pc_id not in held_now:
                    self.post(host, "hq_pseudo_reselect", "/command",
                              {"SelectPc": {"pc_id": {"Pc": pc_id},
                                            "append": True}},
                              f"Pseudo team re-select {pc_id}")
            prove_deadline = time.monotonic() + HQ_SELECTION_PROOF_WINDOW_S
            while time.monotonic() < prove_deadline:
                surface = self.hq_surface(
                    host, "Pseudo team held proof")
                held_now = selected_convertibles(surface) or set()
                if team_set <= held_now:
                    break
                time.sleep(0.1)
            else:
                continue
            break
        else:
            raise ScenarioDeadline(
                f"{host.name}: Pseudo mission {index} conversion team "
                f"never held in the host selection after blazon mode "
                f"settled and re-selection (missing "
                f"{sorted(team_set - held_now)}); the deployment walk "
                f"would read an empty selection — failing before deploy")
        self.events.event("hq_pseudo_team_held", peer=host.name,
                          mission_idx=index, pc_ids=list(team))
        # The deployment walk itself races the Robin-speech gather: the
        # speech scene (Hourglass, first blazon Hourglass) records
        # Timer(50..249) + RecordMove(gather point) + Turn per PC. The
        # Timer is ownerless/immediate, so the Move sits in the hourglass
        # queue until it expires — measured in-engine at ab4c81516: the
        # deployment run (seq 23, ~110 frames to the zone) is
        # interrupted at frame ~181 by the speech Move (seq 16,
        # Normal-vs-Normal InterruptCurrent), and the peasant stops
        # mid-map at the gather point (1282,640), never entering zone
        # 14. A retail player re-presses GoToExit after the speech; the
        # driver does the same, bounded: post msg-1000, watch for the
        # admission, and if the speech Move ate the walk (team still
        # short after the walk had time to land), re-select any
        # convertible the scenes cleared and re-post. No assertion is
        # weakened — the team must still fill before the click.
        admitted = None
        surface = None
        deploy_deadline = time.monotonic() + BARRIER_DEADLINE_S
        deploy_attempts = 0
        held_team = (None, time.monotonic())
        team_dismissals = 0
        while time.monotonic() < deploy_deadline:
            self.post(host, "walk_pseudo_deploy", "/command",
                      {"DispatchStartupMessage": {"msg": 1000, "arg1": 0,
                                                   "arg2": 0}},
                      f"campaign walk pseudo deploy {index}")
            deploy_attempts += 1
            self.events.event("hq_pseudo_deploy_posted", peer=host.name,
                              mission_idx=index, attempt=deploy_attempts)
            # One walk had its chance: the rail run to the zone is
            # ~110 frames; give it a bounded window past that before
            # concluding the speech Move ate it.
            attempt_deadline = time.monotonic() + HQ_SELECTION_PROOF_WINDOW_S
            while time.monotonic() < attempt_deadline:
                surface = self.hq_surface(
                    host, "Pseudo mission-team admission")
                deployment = (surface.get("deployment")
                              if isinstance(surface, dict) else None)
                if isinstance(deployment, dict):
                    admitted = deployment.get("mission_team_indices")
                    if isinstance(admitted, list) and len(admitted) >= len(team):
                        break
                try:
                    sample = self.answer(
                        host, "/state", None,
                        "Pseudo mission-team admission state")
                except RuntimeError:
                    self.require_live("Pseudo mission-team admission")
                    sample = None
                frame = sample.get("frame") if isinstance(sample, dict) else None
                admission = ((sample or {}).get("multiplayer") or {}).get(
                    "admission")
                held_team, team_dismissals = self.dismiss_held_surface(
                    frame, admission, held_team, team_dismissals,
                    HQ_DISMISSAL_BUDGET, "hq_pseudo_team_dismissed")
                time.sleep(0.1)
            else:
                # Interrupted (or still walking): re-establish the held
                # selection the walk reads, then re-post msg-1000.
                surface = self.hq_surface(
                    host, "Pseudo mission-team re-selection")
                held_now = selected_convertibles(surface) or set()
                for pc_id in team:
                    if pc_id not in held_now:
                        self.post(host, "hq_pseudo_reselect", "/command",
                                  {"SelectPc": {"pc_id": {"Pc": pc_id},
                                                "append": True}},
                                  f"Pseudo team re-select {pc_id}")
                self.events.event(
                    "hq_pseudo_deploy_reposted", peer=host.name,
                    mission_idx=index, attempt=deploy_attempts,
                    admitted=admitted)
                continue
            break
        else:
            self.events.event("hq_pseudo_team_surface", peer=host.name,
                              mission_idx=index, surface=surface)
            raise ScenarioDeadline(
                f"{host.name}: Pseudo mission {index} mission team never "
                f"filled after {deploy_attempts} deployment walk(s) "
                f"(admitted {admitted!r}, selected convertible {len(team)}); "
                f"the zone admission that fills `mission_team_indices` "
                f"never landed, so the conversion would credit zero")
        self.events.event("hq_pseudo_team_admitted", peer=host.name,
                          mission_idx=index,
                          mission_team_indices=list(admitted))
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        held = (None, time.monotonic())
        dismissals = 0
        surface = None
        # The pre-conversion completed count, captured from the readiness
        # samples themselves: the resolution proof is a rise between this
        # pair and a later sample, never a count the driver assumed.
        baseline_completed = None
        while time.monotonic() < deadline:
            sample = self.answer(host, "/state", None, "Pseudo conversion state")
            if isinstance(sample, dict):
                count = (sample.get("campaign") or {}).get(
                    "completed_mission_count")
                if isinstance(count, int) and not isinstance(count, bool):
                    baseline_completed = count
            surface = self.hq_surface(host, "Pseudo conversion readiness")
            if isinstance(surface, dict) and surface.get("start_mission_enabled"):
                break
            frame = sample.get("frame") if isinstance(sample, dict) else None
            admission = ((sample or {}).get("multiplayer") or {}).get("admission")
            held, dismissals = self.dismiss_held_surface(
                frame, admission, held, dismissals, HQ_DISMISSAL_BUDGET,
                "hq_pseudo_readiness_dismissed")
            time.sleep(0.1)
        else:
            self.events.event("hq_pseudo_readiness_surface", peer=host.name,
                              mission_idx=index, surface=surface)
            raise ScenarioDeadline(
                f"{host.name}: Pseudo mission {index} conversion gate "
                f"(can_convert_merry_men) never opened at the HQ; published "
                f"surface {surface!r}")
        rect = surface.get("start_mission") if isinstance(surface, dict) else None
        if (not isinstance(rect, dict)
                or not isinstance(rect.get("w"), int) or rect["w"] <= 0
                or not isinstance(rect.get("h"), int) or rect["h"] <= 0):
            raise RuntimeError(
                f"{host.name}: /host-debug published no usable StartMission "
                f"rect for the Pseudo conversion: {surface!r}")
        point = (rect["x"] + rect["w"] // 2, rect["y"] + rect["h"] // 2)
        input_worker.client_xtest_click(host.display, point[0], point[1], self.run)
        self.events.event("hq_pseudo_conversion_clicked", peer=host.name,
                          mission_idx=index, rect=rect, point=list(point))
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        while time.monotonic() < deadline:
            surface = self.hq_surface(host, "Pseudo conversion confirmation")
            if isinstance(surface, dict) and surface.get("confirmation") == "start_mission":
                break
            time.sleep(0.1)
        else:
            raise ScenarioDeadline(
                f"{host.name}: the Pseudo conversion click opened no Yes/No "
                f"confirmation")
        input_worker.client_key(host.display, "Return", self.run)
        self.events.event("hq_pseudo_conversion_confirmed", peer=host.name,
                          mission_idx=index)
        # Proof: the pseudo resolved — gone from accessible, the completed
        # count up from the pre-conversion value, and a fresh mission
        # suggested (or campaign complete). The conversion may span more
        # than one press when the first leaves the threshold unmet, so the
        # readback is a bounded loop over successive samples — never a
        # single sample, never an invented entry. The baseline is the
        # pre-conversion sample the readiness loop already published: it is
        # captured before the click, so a rise can only mean the cascade
        # fired between that pair, never a count the driver assumed.
        before_completed = baseline_completed
        if before_completed is None:
            baseline = self.answer(host, "/state", None,
                                   "Pseudo pre-conversion completed count")
            if isinstance(baseline, dict):
                before_completed = (baseline.get("campaign") or {}).get(
                    "completed_mission_count")
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        held = (None, time.monotonic())
        dismissals = 0
        while time.monotonic() < deadline:
            try:
                sample = self.answer(host, "/state", None,
                                     "Pseudo resolution readback")
            except RuntimeError:
                # The host died after the conversion (D36 shape): a
                # dead peer publishes no further sample, so fail fast
                # naming it instead of burning the full deadline. A
                # refused read from an alive host keeps the loop.
                self.require_live("Pseudo resolution readback")
                time.sleep(0.1)
                continue
            posted = sample.get("campaign") or {}
            completed = posted.get("completed_mission_count")
            accessible = posted.get("accessible_mission_indices") or []
            resolved = (index not in accessible
                        and isinstance(completed, int)
                        and undisclosed_completed_rose(before_completed, completed)
                        and (posted.get("suggested_choice") is not None
                             or posted.get("complete") is True
                             or posted.get("next_mission_idx") is None))
            if resolved:
                self.events.event("hq_pseudo_resolved", peer=host.name,
                                  mission_idx=index, frame=sample.get("frame"),
                                  completed_mission_count=completed,
                                  accessible=list(accessible))
                return
            admission = ((sample or {}).get("multiplayer") or {}).get("admission")
            held, dismissals = self.dismiss_held_surface(
                sample.get("frame"), admission, held, dismissals,
                HQ_DISMISSAL_BUDGET, "hq_pseudo_entry_dismissed")
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"{host.name}: Pseudo mission {index} never resolved after the "
            f"men-to-blazon conversion (blazons still short of "
            f"{facts.get('blazons_to_win')}, or the campaign never "
            f"re-derived)")

    def commit_choice(self, state, step, host):
        """Commit the game's suggestion, deploy it, and read its event back.

        The commands are the same host-authoritative sequence the Sherwood HUD
        sends: `CampaignSelectNextMission`, `SetMenToBlazonConversionMode {
        on: false }` and `DispatchStartupMessage { msg: 1000 }`. The event is
        read from `/events`, never from log text, and is emitted at command
        admission — the mission entry is checked afterwards against a new
        `/state` sample before the choice is proved. Committing never fabricates
        that entry. A bounded `/state` readback confirms the deployment posts
        were admitted at the HQ before the choice event is read back.
        """
        facts = state.get("campaign") or {}
        hq_index = campaign_hq_index(facts)
        if facts.get("current_mission") != hq_index:
            raise RuntimeError(
                f"{host.name}: a mission was chosen off the Sherwood map "
                f"(published HQ index {hq_index}): {facts}")
        index = step["mission_idx"]
        body = {"CampaignSelectNextMission": {"mission_idx": index}}
        # The selection is a host-authored replicated command too. A client
        # that is still predicting ahead when it arrives replays it late, so
        # the new generation can start from divergent sequence allocation.
        self.wait_for_cursors(f"commit campaign choice {index}",
                              allow_peer_lag=True)
        # A Pseudo is never launched — it has no level and a zero beam-me
        # quota, so the playable sequence below (select, blazon-off,
        # msg-1000 walk, StartMission) can never admit a team into it. The
        # game resolves it through the men-to-blazon conversion instead.
        # Detect that from the published profile fact before any select is
        # posted, compose the conversion team, and resolve it through the
        # real HUD blazon branch; the walk then continues from the game's
        # own next suggestion. A missing or partial blazon payload fails
        # closed in `resolve_pseudo_from_hq` — never a silent fall-through
        # to the playable path that hung H39/H40 on mission 2.
        pseudo_facts = self.blazon_pseudo_facts(host, index)
        if pseudo_facts is None and self.pseudo_payload_incomplete(host, index):
            # The surface names a Pseudo but its blazon facts are partial:
            # neither the playable deploy (quota 0 admits nobody) nor the
            # conversion branch (no honest gate/roster to drive) can
            # proceed. Fail before any select is posted — exactly the
            # silent fall-through that hung H39/H40 for 90s.
            self.events.event("hq_pseudo_facts_incomplete", peer=host.name,
                              mission_idx=index)
            raise ScenarioDeadline(
                f"{host.name}: mission {index} is published as a Pseudo "
                f"blazon event, but /host-debug published no well-typed "
                f"blazon facts for it, so the driver cannot resolve it "
                f"honestly and must not fall through to the playable "
                f"deploy — failing before any post")
        if pseudo_facts is not None:
            self.compose_hq_mission_team(host, index)
            self.post(host, "command", "/command", body,
                      f"campaign walk choose pseudo {index}")
            self.resolve_pseudo_from_hq(host, index)
            # A pseudo never enters a level, so no entry is bound for it;
            # the resolution proof above is the game's own /state record.
            # Committing never fabricates an entry: record the choice with
            # `entered_idx` left unset and a `pseudo_resolved` event as the
            # observable outcome instead.
            self.events.event("campaign_pseudo_resolved", peer=host.name,
                              mission_idx=index)
            return
        # Compose the team the chosen mission needs before the deployment
        # message walks it across the log: the HUD gate is the live
        # requirements check, so a blind commit can leave StartMission hidden.
        self.compose_hq_mission_team(host, index)
        self.post(host, "command", "/command", body, f"campaign walk choose {index}")
        # Selecting the mission is itself the deployment interaction on the
        # Sherwood HUD: `dispatch_sherwood_mission_choice` follows the commit
        # with a blazon-mode command and startup message 1000, the script that
        # walks the party across the log into the chosen mission. Posting only
        # the selection leaves the host on the HQ with an unentered choice
        # (D29). These are replicated inputs in the same cursor-aligned window
        # as the selection, so no second wait is needed.
        for name, command, description in (
            ("walk_blazon_off", {"SetMenToBlazonConversionMode": {"on": False}},
             f"campaign walk blazon off {index}"),
            ("walk_deploy", {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}},
             f"campaign walk deploy {index}"),
        ):
            self.post(host, name, "/command", command, description)
        _, at_hq = self.await_deployment_admission(state, index, host)
        if at_hq:
            # The deployment only starts the walk; the HUD control is the exit.
            self.start_mission_from_hq(host, index)
        choice = {
            "seat": host.seat,
            "mission_idx": index,
            "suggested_choice": step["suggested_choice"],
            "accessible": step["accessible"],
            "frame": state.get("frame"),
            "trace_cursor": len(self.trace),
            # The live map-selection screen: the derived `awaiting_choice`
            # predicate must name Sherwood with no committed choice yet.
            "screen": {"map": state.get("map"),
                       "current_mission": facts.get("current_mission"),
                       CAMPAIGN_HQ_KEY: facts.get(CAMPAIGN_HQ_KEY),
                       "next_mission_idx": facts.get("next_mission_idx"),
                       "awaiting_choice": facts.get("awaiting_choice"),
                       "accessible": step["accessible"]},
            "game_event_count": 0,
            "game_event_seat": None,
            "entered_idx": None,
        }
        self.events.event("campaign_choice", peer=host.name, **choice)
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        while time.monotonic() < deadline:
            page = self.answer(host, f"/events?since={self.events_cursor}&limit=200",
                               None, "campaign choice event")
            if isinstance(page, dict):
                self.events_cursor = page.get("next_seq", self.events_cursor)
                events = [item for item in page.get("events", [])
                          if isinstance(item, dict) and item.get("kind") == "campaign_choice"
                          and (item.get("detail") or {}).get("mission_idx") == index]
                if events:
                    choice["game_event_count"] = len(events)
                    choice["game_event_seat"] = events[0].get("seat")
                    break
            time.sleep(0.1)
        else:
            raise ScenarioDeadline(f"no campaign_choice event for mission {index} in /events")
        self.choices.append(choice)
        self.events.event("campaign_choice_observed", peer=host.name, choice=choice)

    # ── direct game handoff (no map choice) ──────────────────────────────

    def record_campaign_handoff(self, state, host, from_mission, to_mission, driver):
        """Record the game's own handoff as an honest choice-proof entry.

        A campaign with one accessible mission hands the party straight to the
        next published mission: there is no Sherwood `awaiting_choice` and no
        `campaign_choice` event to read back. The proof is the pair of live
        indices the game published — never a guessed mission order — plus the
        mission the seats are observed to enter afterwards. `kind` marks the
        entry as a handoff so the oracle does not demand an event or an HQ map
        screen the live game never produced.
        """
        facts = (state or {}).get("campaign") or {}
        choice = {
            "seat": host.seat,
            "kind": "handoff",
            "mission_idx": to_mission,
            "suggested_choice": None,
            "entered_idx": None,
            "from_mission": from_mission,
            "game_event_count": 0,
            "game_event_seat": None,
            # The handoff mission is already visible in the sample that
            # revealed it, so the entry cursor includes that sample (unlike a
            # committed choice, whose mission is entered only afterwards).
            "trace_cursor": max(len(self.trace) - 1, 0),
            "screen": {
                "map": (state or {}).get("map"),
                "current_mission": facts.get("current_mission"),
                CAMPAIGN_HQ_KEY: facts.get(CAMPAIGN_HQ_KEY),
                "next_mission_idx": facts.get("next_mission_idx"),
                "awaiting_choice": facts.get("awaiting_choice"),
                "accessible": facts.get("accessible_mission_indices"),
            },
        }
        self.choices.append(choice)
        self.last_fault_at = time.monotonic()
        self.note_entered_missions()
        self.events.event(f"{driver}_campaign_handoff", peer=host.name,
                          from_mission=from_mission, to_mission=to_mission)
        return choice

    def direct_handoff_at(self, state, step, facts):
        """Whether this decision is the game's direct handoff to a new mission.

        Only a walk step that would otherwise end a mission qualifies, and only
        when the published index actually moved off the one the driver last
        acted on, no map choice is pending and no terminal page is up. Both
        indices come from live facts; the driver never names a mission order.
        """
        index = facts.get("current_mission")
        last = self.walk_last_idx
        return (step["action"] == "end_mission"
                and isinstance(index, int) and not isinstance(index, bool)
                and isinstance(last, int) and not isinstance(last, bool)
                and index != last and index not in self.handoff_indices
                and facts.get("next_mission_idx") is None
                and facts.get("awaiting_choice") is not True
                and not (state or {}).get("presentation"))

    # ── declarative post-resolve campaign choice ───────────────────────

    def commit_declarative_choice(self):
        """Commit the game's suggested next mission after the row's resolves.

        H36 owns its win and its debriefing presses as declarative steps; the
        game still requires a host `CampaignSelectNextMission` on Sherwood
        before it hands the party to the next mission. This step waits for the
        game to publish `awaiting_choice` and then uses the same decision and
        commit path as the imperative walk. It never ends a mission a second
        time, never computes a mission index, and never acts before every
        terminal page the row named has closed.
        """
        step = self.expanded.get("campaign-choice")
        if not step:
            return
        host = self.peer(step["peer"])
        deadline = time.monotonic() + max(
            SESSION_DEADLINE_S, self.expanded.get("settle_deadline_s", 0))
        # The mission the row's debriefing just ended, read before the first
        # poll can observe the replacement mission or its rebuild.
        starting = (((self.latest.get(host.seat) or {}).get("campaign") or {})
                    .get("current_mission"))
        if not isinstance(starting, int) or isinstance(starting, bool):
            starting = None
        while time.monotonic() < deadline:
            self.poll()
            self.dispatch_faults()
            self.note_entered_missions()
            if self.resolves or self.terminal_pending:
                time.sleep(0.1)
                continue
            state = self.latest.get(host.seat)
            facts = (state or {}).get("campaign") or {}
            if starting is None and isinstance(facts, dict):
                starting = facts.get("current_mission")
            decision = campaign_walk_step(state, CAMPAIGN_WALK_RESULT)
            if decision["action"] == "error":
                raise RuntimeError(f"{self.id}: campaign choice error: {decision['reason']}")
            if decision["action"] == "done":
                raise Unprovable(f"{self.id}: campaign completed before the declared choice")
            if decision["action"] == "choose_next":
                self.walk_act(state, decision, host)
                self.walk_last_idx = (state.get("campaign") or {}).get("current_mission")
                self.last_fault_at = time.monotonic()
                self.note_entered_missions()
                self.events.event("declarative_campaign_choice", peer=host.name,
                                  mission_idx=decision["mission_idx"],
                                  suggested_choice=decision["suggested_choice"])
                return
            # A campaign with one accessible mission hands the party straight
            # to the next mission without opening the map. That is the game's
            # handoff, not a missing choice: record the published transition
            # and never invent a command or a mission order.
            index = facts.get("current_mission")
            if (starting is not None and isinstance(index, int) and index != starting
                    and facts.get("next_mission_idx") is None
                    and not (state or {}).get("presentation")):
                self.handoff_indices.add(index)
                self.record_campaign_handoff(state, host, starting, index, "declarative")
                return
            # No suggestion yet: the session is still ending the mission or
            # rebuilding Sherwood. Wait for the game's fact, never re-end.
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"{self.id}: no suggested campaign choice within {SESSION_DEADLINE_S}s "
            "after the debriefing was resolved")

    def note_entered_missions(self):
        """Bind each committed choice to the mission index the game entered."""
        for choice in self.choices:
            if choice.get("entered_idx") is not None:
                continue
            target = choice["mission_idx"]
            after = self.trace[choice.get("trace_cursor", 0):]
            if any(peer["seat"] == 0 and isinstance(sample.get("campaign"), dict)
                   and sample["campaign"].get("current_mission") == target
                   and sample["campaign"].get("next_mission_idx") is None
                   for peer, sample in after):
                choice["entered_idx"] = target

    def run_walk(self):
        """End, answer and choose in a loop until the game publishes complete.

        No peer is relaunched with `--mission`, no dev trigger advances a
        mission, and no mission order is computed here. Each iteration reads
        only the host's `/state`, waits out rebuilds, and lets
        `campaign_walk_step` name the one request to make.
        """
        if self.expanded.get("walk") != "full-campaign":
            raise Unprovable(f"{self.id}: no full-campaign walk binding")
        host = self.peer(0)
        actions = 0
        while True:
            deadline = time.monotonic() + BARRIER_DEADLINE_S
            decision = None
            while time.monotonic() < deadline:
                self.poll()
                self.dispatch_faults()
                self.note_entered_missions()
                state = self.latest.get(0)
                step = campaign_walk_step(state, CAMPAIGN_WALK_RESULT)
                if step["action"] == "error":
                    raise RuntimeError(f"{self.id}: campaign walk error: {step['reason']}")
                if step["action"] == "done":
                    self.note_entered_missions()
                    self.events.event("campaign_walk_done", peer=host.name,
                                      mission_count=step.get("mission_count"), actions=actions)
                    return
                if self.walk_decision_ready(state or {}, step):
                    decision = (state, step)
                    break
                time.sleep(0.1)
            if decision is None:
                raise ScenarioDeadline(
                    f"{self.id}: no campaign decision within {BARRIER_DEADLINE_S}s "
                    f"after action {actions}")
            state, step = decision
            facts = state.get("campaign") or {}
            # A one-accessible-mission campaign hands the party straight to the
            # next mission after the debriefing: no map, no `awaiting_choice`,
            # no `campaign_choice` event. Record the live from/to indices so
            # `campaign-choice` stays observable, then leave the new mission
            # untouched for the walk's own end step.
            if self.direct_handoff_at(state, step, facts):
                index = facts["current_mission"]
                self.handoff_indices.add(index)
                self.record_campaign_handoff(state, host, self.walk_last_idx, index, "walk")
                continue
            self.events.event("campaign_walk_step", peer=host.name, action=step["action"],
                              frame=state.get("frame"), mission_idx=facts.get("current_mission"),
                              awaiting_choice=facts.get("awaiting_choice"))
            self.walk_act(state, step, host)
            self.walk_last_idx = facts.get("current_mission")
            self.last_fault_at = time.monotonic()
            actions += 1
            if actions > MAX_WALK_ACTIONS:
                raise ScenarioDeadline(
                    f"{self.id}: campaign walk exceeded {MAX_WALK_ACTIONS} actions")

    def restart(self, peer, fault):
        """`SIGKILL`, then relaunch as a new process (section 2's process meaning).

        `identity: same` keeps the install home, so the transport identity key
        inside it is the same owner and the seat can be reclaimed; `fresh` gives
        the replacement a new install home, a new identity and no seat.
        """
        peer.signal(signal.SIGKILL, "corpus restart")
        try:
            peer.process.wait(timeout=10)
        except subprocess.TimeoutExpired as error:
            raise ScenarioDeadline(f"{peer.name} survived SIGKILL") from error
        self.events.event("peer_stopped", peer=peer.name, returncode=peer.exit_status())
        if fault["identity"] == "fresh":
            suffix = f"-fresh{peer.launches}"
            for path in (self.run / "installs" / (peer.name + suffix),
                         self.run / "peers" / (peer.name + suffix) / "cwd"):
                path.mkdir(parents=True, exist_ok=True)
            shutil.copytree(OVERLAY, self.run / "peers" / (peer.name + suffix)
                            / "cwd" / "assets" / "core-datadir", dirs_exist_ok=True)
            (self.run / "installs" / (peer.name + suffix) / "mods").mkdir(exist_ok=True)
            peer.install = self.run / "installs" / (peer.name + suffix)
            peer.cwd = self.run / "peers" / (peer.name + suffix) / "cwd"
            peer.name = peer.name + suffix
            peer.log = self.run / "logs" / f"{peer.name}.log"
            peer.logs.append(peer.log)
            peer.samples = self.run / "samples" / f"{peer.name}.jsonl"
        self.activity.pop(peer.seat, None)
        peer.launch()

    def rejoin(self, peer, fault):
        """Kill the guest inside the walk's current mission and reclaim its seat.

        This is H35's same-identity reclaim staged by H39's walk: the drop
        index is the host's live `campaign.current_mission`, never the scenario
        threshold and never a `--mission` launch value. The handler blocks
        until the guest is back in that same mission with a fresh compared hash
        boundary, so the walk cannot end the mission under the reconnect.
        """
        facts = (self.latest.get(0) or {}).get("campaign") or {}
        index = facts.get("current_mission")
        threshold = fault["at"]["mission_index"]
        if (not isinstance(index, int) or isinstance(index, bool)
                or index < threshold or index == campaign_hq_index(facts)):
            raise Unprovable(
                f"{self.id}: rejoin fired outside a mission at index >= {threshold}: {facts}")
        row = {
            "seat": peer.seat,
            "identity": fault["identity"],
            "threshold": threshold,
            "index_before": index,
            "index_after": None,
            "hq_index": campaign_hq_index(facts),
            "trace_cursor_before": len(self.trace),
            "host_frame_before": (self.latest.get(0) or {}).get("frame"),
            "guest_frame_before": (self.latest.get(peer.seat) or {}).get("frame"),
            "hash_boundary_before": ((self.latest.get(peer.seat) or {}).get("multiplayer") or {})
                                    .get("last_compared_hash_frame"),
            "hash_generation_before": ((self.latest.get(peer.seat) or {}).get("multiplayer") or {})
                                      .get("begin_sim_frame"),
            "hash_generation_after": None,
            "hash_boundary_after": None,
            "guest_campaign_leak": False,
        }
        self.rejoins.append(row)
        self.events.event("fault", peer=peer.name, fault="rejoin", at=fault["at"],
                          mission_index=index, identity=fault["identity"])
        peer.signal(signal.SIGKILL, "corpus mid-campaign rejoin")
        try:
            peer.process.wait(timeout=10)
        except subprocess.TimeoutExpired as error:
            raise ScenarioDeadline(f"{peer.name} survived SIGKILL") from error
        self.events.event("peer_stopped", peer=peer.name, returncode=peer.exit_status(),
                          mission_index=index)
        # `poll()` leaves `latest` untouched for a peer with no fresh `/state`,
        # so the killed guest's last admitted sample would otherwise survive
        # into both waits below. Drop it before the replacement starts.
        self.latest.pop(peer.seat, None)
        # `identity: same` is the corpus contract: the replacement keeps the
        # install home and therefore the transport key that owns this seat.
        peer.launch()
        # Everything past this cursor belongs to the replacement process. The
        # hash wait counts boundaries from here, never from the pre-kill sample.
        row["trace_cursor_after"] = len(self.trace)
        self.await_rejoin(peer, row)

    def await_rejoin(self, peer, row):
        """Bound the reclaim, then require two fresh comparisons after return.

        Both waits read only the replacement process: the pre-kill sample was
        removed from `latest` and the trace cursor marks where the replacement
        begins. A stale admitted state cannot release the first wait, and a
        stale compared frame cannot seed the second one.
        """
        deadline = time.monotonic() + SESSION_DEADLINE_S
        while time.monotonic() < deadline:
            self.poll()
            latest = self.latest.get(peer.seat) or {}
            multiplayer = latest.get("multiplayer") or {}
            if (multiplayer.get("admission") in RUNNING_PHASES
                    and multiplayer.get("begin_sim_frame") is not None
                    and latest.get("frame") is not None):
                break
            time.sleep(0.1)
        else:
            raise ScenarioDeadline(
                f"{peer.name}: no admitted frame after the mid-campaign rejoin within "
                f"{SESSION_DEADLINE_S}s")
        facts = (self.latest.get(0) or {}).get("campaign") or {}
        index = facts.get("current_mission")
        if index != row["index_before"]:
            raise RuntimeError(
                f"{self.id}: the host advanced from mission {row['index_before']} to "
                f"{index} while the guest rejoined")
        row["index_after"] = index
        self.events.event("rejoin_returned", peer=peer.name, seat=peer.seat,
                          mission_index=index, identity=row["identity"])
        deadline = time.monotonic() + BARRIER_DEADLINE_S
        seen_after = set()
        while time.monotonic() < deadline:
            self.poll()
            for sample_peer, sample in self.trace[row["trace_cursor_after"]:]:
                if sample_peer["seat"] != peer.seat:
                    continue
                fresh = sample.get("multiplayer") or {}
                fresh_compared = fresh.get("last_compared_hash_frame")
                if isinstance(fresh_compared, int):
                    seen_after.add((fresh.get("begin_sim_frame"), fresh_compared))
            multiplayer = (self.latest.get(peer.seat) or {}).get("multiplayer") or {}
            compared = multiplayer.get("last_compared_hash_frame")
            generation = multiplayer.get("begin_sim_frame")
            if isinstance(compared, int):
                # A snapshot adoption starts a new simulation generation whose
                # frame counter begins again; a smaller absolute frame is then
                # real progress, not a regression.
                progress = (generation != row["hash_generation_before"]
                            or row["hash_boundary_before"] is None
                            or compared > row["hash_boundary_before"])
                if progress:
                    row["hash_generation_after"] = generation
                    row["hash_boundary_after"] = compared
                    if len(seen_after) >= 2:
                        self.events.event("rejoin_hash_after", peer=peer.name,
                                          frame=compared, mission_index=index,
                                          generation=generation)
                        return compared
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"{peer.name}: no compared hash frame after rejoining mission {index} within "
            f"{BARRIER_DEADLINE_S}s")

    # ── two-session resume (H41) ───────────────────────────────────────

    def count_guest_save_writes(self):
        """New save files in a guest's own install, against this run's baseline.

        The host's slot lives in its install too, but only guests are forbidden
        a campaign slot here. This reads filenames, not save bytes or log text.
        """
        total = 0
        for peer in self.peers:
            if peer.seat == 0:
                continue
            directory = peer.install / "saves"
            files = campaign_slot_files(directory)
            baseline = set(self.save_baseline.get(peer.seat, []))
            total += sum(name not in baseline for name in files)
        return total

    def snapshot_session(self, identifier, index):
        """One CP03-shaped row from the live processes and their installs."""
        host = self.peer(0)
        leak = any(peer["seat"] != 0 and isinstance(sample.get("campaign"), dict)
                   for peer, sample in self.trace)
        return {
            "id": identifier,
            "slot": str(host.install),
            "mission_index": index,
            "assignments": {str(peer.seat): [peer.role, peer.name] for peer in self.peers},
            "guest_save_writes": self.count_guest_save_writes(),
            "launches": {str(peer.seat): [peer.launches] for peer in self.peers},
            "guest_campaign_leak": leak,
        }

    def session_cut(self, fault):
        """Stop both processes in a running mission, then relaunch the pair.

        The cut index comes from the host's published `/state.campaign`, not from
        the scenario threshold or a `--mission` launch. The second process run
        keeps every install home and roster entry, so the slot identity the
        driver records is the same one both runs see.
        """
        facts = (self.latest.get(0) or {}).get("campaign") or {}
        index = facts.get("current_mission")
        threshold = fault["at"]["mission_index"]
        if (not isinstance(index, int) or isinstance(index, bool)
                or index < threshold or index == campaign_hq_index(facts)):
            raise Unprovable(
                f"{self.id}: session cut fired outside a mission at index >= {threshold}: {facts}")
        before = self.snapshot_session("session-1", index)
        self.sessions.append(before)
        self.events.event("session_cut", at=fault["at"], mission_index=index,
                          slot=before["slot"], assignments=before["assignments"])
        for peer in list(self.peers):
            peer.signal(signal.SIGKILL, "corpus session cut")
            try:
                peer.process.wait(timeout=10)
            except subprocess.TimeoutExpired as error:
                raise ScenarioDeadline(f"{peer.name} survived the session cut") from error
            self.events.event("peer_stopped", peer=peer.name, returncode=peer.exit_status(),
                              reason="corpus session cut")
        # Samples from the first run must not stand in for the second one.
        self.latest.clear()
        host = self.peer(0)
        host.launch()
        # The relaunched host is a new lobby: its connect string is not the one
        # peer1 was launched with in the first run. `Peer.argv` reads
        # `scenario.connect` at launch time, so update it before peer1 starts or
        # the second session never admits a client (H41's stale-connect hang).
        self.connect = self.wait(
            "the relaunched host publishes its connect string",
            self.connect_string, seconds=BOOT_S)
        self.events.event("connect_string", after="session-cut", value=self.connect)
        for peer in self.peers:
            if peer is host:
                continue
            peer.launch()
        self.events.event("session_relaunched", launches={
            str(peer.seat): peer.launches for peer in self.peers})
        self.await_session_resume(before)

    def await_session_resume(self, row):
        """Bound the second run's admission and require the same cut mission."""
        deadline = time.monotonic() + SESSION_DEADLINE_S
        while time.monotonic() < deadline:
            self.poll()
            admitted = all(
                (self.latest.get(peer.seat) or {}).get("frame") is not None
                and ((self.latest.get(peer.seat) or {}).get("multiplayer") or {}).get("admission")
                in RUNNING_PHASES
                for peer in self.peers)
            if admitted:
                facts = (self.latest.get(0) or {}).get("campaign") or {}
                index = facts.get("current_mission")
                if index != row["mission_index"]:
                    raise RuntimeError(
                        f"{self.id}: the second run resumed mission {index}, not the cut "
                        f"mission {row['mission_index']}")
                self.events.event("session_resumed", seat=0, mission_index=index,
                                  launches={str(peer.seat): peer.launches
                                            for peer in self.peers})
                return
            time.sleep(0.1)
        raise ScenarioDeadline(
            f"{self.id}: no admitted pair after the session cut within {SESSION_DEADLINE_S}s")

    def advance_one_mission(self, target):
        """Advance exactly one mission after the resume, by the game's own choice.

        The same walk step that drives H39 names each request; the only extra
        rule is the row's stop condition — the host published a newer mission
        than the cut one and is no longer rebuilding it.
        """
        host = self.peer(0)
        actions = 0
        while True:
            deadline = time.monotonic() + BARRIER_DEADLINE_S
            decision = None
            while time.monotonic() < deadline:
                self.poll()
                self.dispatch_faults()
                self.note_entered_missions()
                state = self.latest.get(0)
                step = campaign_walk_step(state, CAMPAIGN_WALK_RESULT)
                if step["action"] == "error":
                    raise RuntimeError(f"{self.id}: resumed walk error: {step['reason']}")
                if step["action"] == "done":
                    raise Unprovable(f"{self.id}: campaign completed before the resume advanced")
                facts = (state or {}).get("campaign") or {}
                index = facts.get("current_mission")
                if (isinstance(index, int) and index > target
                        and facts.get("next_mission_idx") is None):
                    if index not in self.handoff_indices:
                        self.handoff_indices.add(index)
                        self.record_campaign_handoff(
                            state, host, self.walk_last_idx, index, "walk")
                    return index
                if self.walk_decision_ready(state or {}, step):
                    decision = (state, step)
                    break
                time.sleep(0.1)
            if decision is None:
                raise ScenarioDeadline(
                    f"{self.id}: no resumed-walk decision within {BARRIER_DEADLINE_S}s "
                    f"after action {actions}")
            state, step = decision
            facts = (state.get("campaign") or {})
            if self.direct_handoff_at(state, step, facts):
                index = facts["current_mission"]
                self.handoff_indices.add(index)
                self.record_campaign_handoff(state, host, self.walk_last_idx, index, "walk")
                continue
            self.walk_act(state, step, host)
            self.walk_last_idx = ((state.get("campaign") or {}).get("current_mission"))
            self.last_fault_at = time.monotonic()
            actions += 1
            if actions > MAX_WALK_ACTIONS:
                raise ScenarioDeadline(
                    f"{self.id}: resumed walk exceeded {MAX_WALK_ACTIONS} actions")

    def run_two_session(self):
        """H41's imperative mode: one session, a cut, then a second process run."""
        if self.expanded.get("walk") != "two-session":
            raise Unprovable(f"{self.id}: no two-session walk binding")
        cut = next((fault for fault in self.faults if fault["fault"] == "session-cut"), None)
        if cut is None:
            raise Unprovable(f"{self.id}: no session-cut fault in the two-session row")
        self.wait("the session cut inside a running mission",
                  lambda: len(self.sessions) >= 1,
                  seconds=BARRIER_DEADLINE_S + BOOT_S)
        before = self.sessions[0]
        index = self.advance_one_mission(before["mission_index"])
        after = self.snapshot_session("session-2", index)
        self.sessions.append(after)
        self.events.event("session_two_done", mission_index=index,
                          slot=after["slot"], assignments=after["assignments"])

    # ── the scenario script ────────────────────────────────────────────

    def start(self):
        host_spec = next(item for item in self.expanded["peers"] if item["role"] == "host")
        host = Peer(host_spec, "host", self)
        self.peers.append(host)
        host.launch()
        self.connect = self.wait("host publishes its connect string", self.connect_string,
                                 seconds=BOOT_S)
        (self.run / "connect.json").write_text(json.dumps(self.connect, indent=2) + "\n")
        self.events.event("connect_string", value=self.connect)
        for spec in self.expanded["peers"]:
            if spec["role"] == "host":
                continue
            self.join(spec)
        # Files present before any fault are the install's own startup state,
        # not a campaign slot a guest wrote during the run (H41/H40).
        for peer in self.peers:
            self.save_baseline[peer.seat] = campaign_slot_files(peer.install / "saves")
        if self.faults and not self.expanded.get("walk"):
            self.wait("every fault's trigger", lambda: not self.faults,
                      seconds=BARRIER_DEADLINE_S + BOOT_S)
        if self.expanded.get("walk"):
            # The imperative walk owns the timeline: a fault staged on the
            # mission index cannot fire until the game has entered that mission,
            # which only happens here. Waiting for it before the walk would
            # deadlock on a session that is still in mission one.
            if self.expanded["walk"] == "two-session":
                self.run_two_session()
            else:
                self.run_walk()
        else:
            # A declarative campaign row ends its mission and answers its page
            # above; the game's own Sherwood choice is the last step before the
            # session can reach the next mission together.
            self.commit_declarative_choice()
        self.settle()

    def connect_string(self):
        multiplayer = (self.latest.get(0) or {}).get("multiplayer") or {}
        value = multiplayer.get("connect_string")
        return json.loads(value) if value else None

    def join(self, spec):
        start = spec.get("start", "launch")
        if "join_at_frame" in start:
            self.wait(f"host reaches frame {start['join_at_frame']} before the join",
                      lambda: ((self.latest.get(0) or {}).get("frame") or 0)
                      >= start["join_at_frame"])
        elif "join_at_barrier" in start:
            name = start["join_at_barrier"]
            self.wait(f"barrier `{name}` before the join",
                      lambda: bool(barrier_samples(name, "reached", self.trace)))
        peer = Peer(spec, f"peer{spec['seat']}", self)
        self.peers.append(peer)
        peer.launch()

    # ── judgement ──────────────────────────────────────────────────────

    def judge(self):
        record = self.record()
        results, failures = [], []
        for expectation in self.expanded["expect"]:
            try:
                ok, detail, observed = evaluate_expectation(expectation, record)
            except Unprovable as error:
                ok, detail, observed = False, str(error), None
            results.append({"assert": expectation["assert"], "expectation": expectation,
                            "ok": ok, "detail": detail, "observed": observed})
            if not ok:
                failures.append(f"{self.id}: {detail}")
        return results, failures


# ── orchestration ────────────────────────────────────────────────────────


def loopback_only():
    interfaces = json.loads(subprocess.check_output(["ip", "-j", "link", "show"], timeout=10))
    return sorted(item["ifname"] for item in interfaces) == ["lo"]


def confine(argv):
    """Re-exec inside a loopback-only user/network namespace (section 5)."""
    if loopback_only():
        return
    if shutil.which("unshare") is None:
        raise PrerequisiteMissing("executable: unshare is not on PATH")
    os.execvp("unshare", ["unshare", "--user", "--map-root-user", "--net",
                          sys.executable, str(Path(__file__).resolve()), *argv])


X_SOCKET_DIR = Path("/tmp/.X11-unix")
X_DISPLAY_RANGE = range(100, 300)


def display_lock_path():
    return Path(tempfile.gettempdir()) / "robin-xvfb-display.lock"


def start_display(run, scope, budget_s):
    # Xvfb used to publish its display over an inherited `-displayfd` pipe. A
    # systemd service cannot inherit that pipe, so allocate a display number
    # under a lock and wait for its socket instead. The reservation is only
    # real once that socket exists: releasing the lock at selection time lets
    # a second scenario in the pool scan an empty socket directory and pick
    # the same number, so Xvfb refuses to start ("Server is already active
    # for display N"), its game never gets a window and the modal stalls the
    # frame. Hold the lock until the socket appears (or startup fails) — it
    # serialises the few seconds of Xvfb startup, never a whole scenario.
    lock = display_lock_path().open("a+")
    with lock:
        import fcntl
        fcntl.flock(lock, fcntl.LOCK_EX)
        used = {p.name[1:] for p in X_SOCKET_DIR.glob("X*")} if X_SOCKET_DIR.exists() else set()
        number = next((n for n in X_DISPLAY_RANGE if str(n) not in used), None)
        if number is None:
            raise PrerequisiteMissing("X server: no display number left between 100 and 299")
        lock.write(f"{number} {os.getpid()}\n")
        lock.flush()
        display = f":{number}"
        unit = supervised.unit_name(f"{scope}-xvfb-{number}")
        env = os.environ.copy()
        argv = supervised.command(
            ["Xvfb", display, "-screen", "0", "1280x1024x24", "-nolisten", "tcp", "-ac"],
            unit=unit, budget_s=budget_s, env=env,
        )
        with (run / "xvfb.log").open("w") as log:
            xvfb = subprocess.Popen(argv, cwd=run, env=env, start_new_session=True,
                                    stdout=log, stderr=subprocess.STDOUT)
        xvfb.unit = unit
        xvfb.name = "xvfb"
        deadline = time.monotonic() + 15
        socket_path = X_SOCKET_DIR / f"X{number}"
        while time.monotonic() < deadline:
            if socket_path.exists():
                return xvfb, display
            if xvfb.poll() is not None:
                break
            time.sleep(0.1)
        supervised.stop(unit)
        raise PrerequisiteMissing(f"X server: {display} never became ready; see {run / 'xvfb.log'}")


def run_scenario(identifier, expanded, options, evidence):
    run = run_directory(evidence, identifier)
    # Section 5: the expanded scenario is evidence, not something the reader
    # must reconstruct from `extends`.
    (run / "scenario.json").write_text(json.dumps(expanded, indent=2) + "\n")
    (run / "binary.sha256").write_text(digest(options.binary) + "\n")
    events = Transcript(run / "events.jsonl", time.monotonic())
    summary = {
        "id": identifier,
        "layer": "process",
        "chain": expanded["chain"],
        "requires": expanded.get("requires", []),
        "snapshot": options.snapshot,
        "campaign_walk": getattr(options, "campaign_walk", False),
        "walk": expanded.get("walk"),
        "terminal": expanded.get("terminal"),
        "binary_sha256": digest(options.binary),
        "data": str(options.data),
        "verdict": None,
        "checks": [],
        "failures": [],
    }
    children, scenario = [], None
    try:
        # Section 4: the run owns the account's data directory, so a module that
        # still resolves per-install state through `dirs::data_dir()` writes into
        # this run instead of the account.
        for directory in (run / "account-data", run / "account-config", run / "account-cache"):
            directory.mkdir(exist_ok=True)
        installed = install_facts(run / "account-data")
        before = snapshot_facts(installed)
        scenario = ScenarioRun(identifier, expanded, options.binary, options.data, run,
                               events)

        def interrupted(signum, _frame):
            raise DriverInterrupted(f"scenario interrupted by signal {signum}")

        signal.signal(signal.SIGINT, interrupted)
        signal.signal(signal.SIGTERM, interrupted)
        signal.signal(signal.SIGALRM, interrupted)
        signal.alarm(row_budget_s(expanded))
        verify_client(options.binary, {"binary_sha256": summary["binary_sha256"]})
        scenario.start()
        results, failures = scenario.judge()
        summary["checks"] = results
        summary["failures"] = failures
        summary["trace_samples"] = len(scenario.trace)
        summary["faults_fired"] = scenario.fired
        summary["campaign_choices"] = scenario.choices
        summary["rejoins"] = scenario.rejoins
        summary["sessions"] = scenario.sessions
        summary["terminals"] = scenario.terminals
        summary["peers"] = peer_summaries(scenario)
        after = snapshot_facts(installed)
        summary["install_isolation"] = {"before": before, "after": after,
                                        "unchanged": before == after}
        if before != after:
            summary["failures"].append(
                f"{identifier}: per-install state changed outside ROBINHOOD_INSTALL_HOME: {installed}"
            )
        summary["verdict"] = "observed" if not summary["failures"] else "failed"
    except DriverInterrupted:
        raise
    except ScenarioDeadline as error:
        summary["verdict"] = "hang"
        summary["failures"].append(f"{identifier}: {error}")
    except Unprovable as error:
        summary["verdict"] = "unprovable"
        summary["failures"].append(f"{identifier}: {error}")
    except Exception as error:
        summary["verdict"] = "failed"
        summary["failures"].append(f"{identifier}: {type(error).__name__}: {error}")
        summary["traceback"] = traceback.format_exc()
    finally:
        signal.alarm(0)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        if scenario is not None:
            summary.setdefault("peers", peer_summaries(scenario))
        (run / "hashes.json").write_text(json.dumps(hash_manifest(scenario), indent=2) + "\n")
        summary["elapsed_s"] = round(time.monotonic() - events.started, 3)
        servers = [peer.xvfb for peer in scenario.peers] if scenario is not None else []
        supervised.cleanup(children + servers, summary, event=events.event)
        (run / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")
        events.event("summary", id=identifier, verdict=summary["verdict"],
                     failures=summary["failures"])
        events.close()
    missing = [name for name in EVIDENCE_FILES if not (run / name).exists()]
    if missing:
        raise RuntimeError(f"{run} is missing section-5 evidence: {missing}")
    return summary, run


def run_one(identifier, *, scenarios, defaults, contract, binary, data, snapshot, evidence,
            campaign_walk=False):
    """One scenario, with everything it needs spelled out.

    A module-level function with keyword arguments rather than a closure: the
    parallel path pickles this callable, and a closure cannot be pickled.
    """
    expanded = scenario_corpus.expanded(identifier, scenarios, defaults, contract)
    arguments = argparse.Namespace(binary=binary, data=data, snapshot=snapshot,
                                   campaign_walk=campaign_walk)
    return run_scenario(identifier, expanded, arguments, evidence)


def run_selected(selected, run, jobs):
    """Run every selected scenario, up to `jobs` at a time, in selection order.

    A scenario owns its display, its install-isolated data directory and its
    ports, so two of them do not collide. They do share the host's cores, which
    is why `jobs` is the caller's decision and not this function's: the gate
    runs one at a time because its faults fire at frame N, and a starved client
    reaches frame N late.

    Processes, not threads: a scenario installs signal handlers, and Python only
    allows that on a process's main thread. `fork` keeps the child's `__main__`
    — and therefore the callable being pickled — identical to the parent's.
    """
    if jobs <= 1 or len(selected) <= 1:
        return [run(identifier) for identifier in selected]
    context = multiprocessing.get_context("fork")
    with concurrent.futures.ProcessPoolExecutor(max_workers=jobs,
                                                mp_context=context) as pool:
        futures = [pool.submit(run, identifier) for identifier in selected]
        return [future.result() for future in futures]


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", type=Path, required=True,
                        help="pinned robin executable built with the multiplayer release features")
    parser.add_argument("--data", type=Path, required=True,
                        help="game-data root containing Data/ (ROBINHOOD_DATA_DIR)")
    parser.add_argument("--evidence", type=Path, required=True)
    parser.add_argument("--snapshot", required=True,
                        help="source revision the supplied executable was built from")
    parser.add_argument("--scenarios", type=Path, default=CORPUS)
    parser.add_argument("--only", action="append", metavar="ID", default=None,
                        help="run one selected scenario (operator debugging; the gate runs all)")
    parser.add_argument("--jobs", type=int, default=1, metavar="N",
                        help="run up to N scenarios at once (default 1). A scenario is "
                             "frame-timed and shares the host's cores, so raise this only "
                             "after measuring the whole corpus on the host.")
    parser.add_argument("--campaign-walk", action="store_true",
                        help="run only rows bound to an imperative campaign mode "
                             "(H39 full run, H41 two-session); the row carries the binding")
    options = parser.parse_args(argv)
    if options.jobs < 1:
        parser.error(f"--jobs takes a positive count, not {options.jobs}")
    raw = list(sys.argv[1:]) if argv is None else list(argv)

    missing = require_prerequisites(options.binary, options.data)
    if missing:
        for item in missing:
            print(f"multiplayer-e2e: prerequisite missing: {item}", file=sys.stderr)
        return 3
    confine(raw)

    evidence = options.evidence.resolve()
    try:
        require_empty(evidence)
    except PrerequisiteMissing as error:
        print(f"multiplayer-e2e: {error}", file=sys.stderr)
        return 3
    evidence.mkdir(parents=True, exist_ok=True)
    try:
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus(options.scenarios)
    except scenario_corpus.ContractError as error:
        print(f"multiplayer-e2e: {error}", file=sys.stderr)
        return 3
    problems = scenario_corpus.validate(defaults, scenarios, contract)
    if problems:
        for problem in problems:
            print(f"multiplayer-e2e: corpus: {problem}", file=sys.stderr)
        return 3
    selected, skipped, refused = select(scenarios)
    promised = sorted(identifier for identifier in scenarios
                      if proves_layer(scenarios, identifier) == PROCESS_LAYER)
    if sorted(set(selected) | {item["id"] for item in refused}) != promised:
        print("multiplayer-e2e: a process row has no outcome in this suite: "
              f"{sorted(set(promised) ^ (set(selected) | {item['id'] for item in refused}))}",
              file=sys.stderr)
        return 3
    if options.only:
        unknown = sorted(set(options.only) - set(selected))
        if unknown:
            print(f"multiplayer-e2e: --only {unknown}: not selected at the process layer",
                  file=sys.stderr)
            return 3
        selected = [identifier for identifier in selected if identifier in set(options.only)]
    if options.campaign_walk:
        walk_rows = [identifier for identifier in selected
                     if scenarios[identifier][1].get("walk")]
        if not walk_rows:
            print("multiplayer-e2e: --campaign-walk selected no row with a walk binding",
                  file=sys.stderr)
            return 3
        selected = walk_rows

    suite = {"suite": "multiplayer-e2e", "layer": "process",
             "snapshot": options.snapshot, "selected": selected, "skipped": skipped,
             "refused": refused, "scenarios": {}, "verdicts": {}}
    started = time.monotonic()
    try:
        binary = snapshot_client(options.binary.resolve(strict=True), evidence, suite)
        (evidence / "binary.sha256").write_text(suite["binary_sha256"] + "\n")
        subprocess.run(["ip", "link", "set", "lo", "up"], check=True, timeout=10)
        run = functools.partial(run_one, scenarios=scenarios, defaults=defaults,
                                contract=contract, binary=binary,
                                data=options.data.resolve(),
                                snapshot=options.snapshot, evidence=evidence,
                                campaign_walk=options.campaign_walk)
        for identifier, (result, run_dir) in zip(selected,
                                                 run_selected(selected, run, options.jobs)):
            suite["scenarios"][identifier] = {"verdict": result["verdict"],
                                              "failures": result["failures"],
                                              "evidence": str(run_dir)}
            suite["verdicts"][identifier] = result["verdict"]
    except PrerequisiteMissing as error:
        suite["prerequisites_missing"] = [str(error)]
        print(f"multiplayer-e2e: prerequisite missing: {error}", file=sys.stderr)
    except DriverInterrupted as error:
        suite["interrupted"] = str(error)
    except Exception as error:
        suite["error"] = f"{type(error).__name__}: {error}"
        suite["traceback"] = traceback.format_exc()

    hangs = sorted(identifier for identifier, document in suite["scenarios"].items()
                   if document["verdict"] == "hang")
    suite["harness_gaps"] = [item["id"] for item in refused]
    suite["verdict"] = suite_verdict(bool(suite.get("prerequisites_missing")),
                                     bool(suite.get("interrupted")), hangs, refused,
                                     suite["verdicts"])
    suite["elapsed_s"] = round(time.monotonic() - started, 3)
    (evidence / "summary.json").write_text(json.dumps(suite, indent=2) + "\n")
    print(json.dumps({"verdict": suite["verdict"], "verdicts": suite["verdicts"],
                      "refused": [item["id"] for item in refused],
                      "skipped": [item["id"] for item in skipped]}, indent=2), flush=True)

    return suite_exit_code(suite["verdict"])


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
