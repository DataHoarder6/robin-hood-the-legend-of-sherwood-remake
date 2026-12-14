"""Pure campaign-walk decisions and the H39 process-row binding (issue #110).

The step function is a function of the host's published `/state` facts and the
driver's planned mission result: it never computes mission order. The corpus
binding test reads the same document the process suite reads, so a row that
claims the full walk must declare the assertions that prove it.
"""

from pathlib import Path
import copy
import itertools
import sys
import tempfile
import types
import unittest
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

import multiplayer_e2e as suite
import scenario_corpus


def debriefing_kind(variant="Debriefing"):
    """`/state.presentation.kind` is an externally tagged `ModalKind`."""
    return {variant: {"text_id": {"Win": {"index": 0}}}}


def campaign_facts(**overrides):
    facts = {
        "current_mission": 1,
        "accessible_mission_indices": [2],
        "next_mission_idx": None,
        "suggested_choice": None,
        "complete": False,
        "mission_count": 12,
        "completed_mission_count": 3,
        "awaiting_choice": False,
        "sherwood_mission_idx": 0,
    }
    facts.update(overrides)
    return facts


_DEFAULT_FACTS = object()


def state(facts=_DEFAULT_FACTS, presentation=None, **overrides):
    sample = {
        "frame": 100,
        "map": "leicester",
        "multiplayer": {"admission": "running", "desync_count": 0},
        "campaign": campaign_facts() if facts is _DEFAULT_FACTS else facts,
        "presentation": presentation,
    }
    sample.update(overrides)
    return sample


class PseudoBlazonGateTest(unittest.TestCase):
    """Mission 2 (Pseudo, quota 0) must never take the playable HQ path.

    H39/H40 r4: the driver selected Robin, posted blazon-off + msg-1000,
    saw `campaign_deployment_admitted`, then waited 90s for a StartMission
    gate the Sherwood zone can never open (team < 0 admits nobody for a
    zero-quota Pseudo). The regression: a Pseudo composition selects the
    published convertible peasants, and a Pseudo commit resolves through
    the men-to-blazon HUD branch with a `/state` proof — never a played
    entry, never a hang.

    H39 at 5ca6bd04c refined that: selection alone still hung, because
    seat selection never fills `mission_team_indices` — the zone admits
    a selected PC only after the msg-1000 walk, and the conversion
    credits from the team. The walk in blazon mode (no quota cap) is
    now required, with a bounded wait on the published team.
    """

    def pseudo_deployment(self, **overrides):
        deployment = {
            "mission_idx": 2,
            "committed": False,
            "control": "Shared",
            "mission_type": "Pseudo",
            "is_pseudo": True,
            "beam_mes": 0,
            "required_characters": [0],
            "required_actions": [],
            "team_requirements_met": False,
            "blazons_to_win": 3,
            "blazons_current": 0,
            "can_convert_merry_men": True,
            "can_convert_money": True,
            "can_convert_mission": True,
            "convertible_pc_ids": [52, 53, 54, 55, 56, 57, 58, 59, 60],
            "candidates": [
                {"pc_id": 51, "campaign_character": 0, "profile_index": 0,
                 "selected": True, "owning_seat": 0,
                 "satisfies": ["character:0"]},
                {"pc_id": 52, "campaign_character": 1, "profile_index": 7,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 53, "campaign_character": 2, "profile_index": 7,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 54, "campaign_character": 3, "profile_index": 8,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 55, "campaign_character": 4, "profile_index": 7,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 56, "campaign_character": 5, "profile_index": 7,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 57, "campaign_character": 6, "profile_index": 7,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 58, "campaign_character": 7, "profile_index": 8,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 59, "campaign_character": 8, "profile_index": 8,
                 "selected": False, "owning_seat": None, "satisfies": []},
                {"pc_id": 60, "campaign_character": 9, "profile_index": 8,
                 "selected": False, "owning_seat": None, "satisfies": []},
            ],
        }
        deployment.update(overrides)
        return deployment

    def bare_run(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", display=":99",
                                     alive=lambda: True)
        run.peers = [host]
        run.run = Path("/tmp/evidence")
        run.trace = []
        run.choices = []
        run.latest = {0: {"frame": 100}}
        run.events_cursor = 0
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.poll = mock.Mock()
        run.wait_for_cursors = mock.Mock()
        run.dismiss_held_surface = mock.Mock(
            side_effect=lambda frame, admission, held, dismissals,
            budget, event: (held, dismissals))
        return run, host

    def tracking_answer(self, run, deployment, resolved=False,
                        speech_eats_first_walk=False):
        live = {"selected": set(), "frame": 100, "reads": 0,
                "converted": False, "walked": False,
                "walked_selected": set(), "sweep_at_frame": None,
                "walk_posts": 0}
        completed_before = 13

        def answer(peer, path, body, description):
            live["reads"] += 1
            if path == "/state":
                frame = live["frame"]
                live["frame"] += 1
                # Measured in-engine (H39 @ ab4c81516): ~25 frames after a
                # Pseudo commit and/or blazon-on, the Sherwood script's
                # own scenes clear the seat selection (post-map LockUser
                # scene; Robin-speech `Select(0)`). Model that sweep here
                # so a driver that selects before those posts sees the
                # selection vanish — exactly the live failure.
                if live["sweep_at_frame"] is not None \
                        and frame >= live["sweep_at_frame"]:
                    live["selected"].clear()
                    live["sweep_at_frame"] = None
                # The conversion takes effect when the driver confirms it
                # (the Return keypress, mocked separately): model that
                # boundary explicitly, so pre-conversion readbacks publish
                # the unresolved campaign and post-conversion readbacks
                # publish the resolved one — never both at once.
                if resolved and live["converted"]:
                    facts = campaign_facts(
                        current_mission=0, accessible_mission_indices=[31],
                        suggested_choice=31, completed_mission_count=14,
                        awaiting_choice=True)
                else:
                    facts = campaign_facts(
                        current_mission=0, accessible_mission_indices=[2],
                        suggested_choice=2,
                        completed_mission_count=completed_before,
                        awaiting_choice=True)
                return {"frame": frame, "map": "sherwood",
                        "multiplayer": {"admission": "not_required"},
                        "campaign": facts}
            if live["reads"] == 1:
                return {"sherwood_hud": {"deployment": deployment,
                                         "start_mission_enabled": True,
                                         "start_mission": {"x": 0, "y": 0,
                                                           "w": 10, "h": 10},
                                         "confirmation": None}}
            published = dict(deployment)
            published["candidates"] = [
                {**c, "selected": c.get("pc_id") in live["selected"]}
                for c in deployment.get("candidates") or []
            ]
            # The Sherwood zone admits a selected PC into the mission
            # team only after the msg-1000 walk (`EnterZone` ->
            # `AddPCToMissionTeam`): publish the admitted team from the
            # selection *at dispatch time* once walked, empty before it —
            # the seam the H39 fix waits on. Snapshotting at dispatch is
            # what makes a post-selection sweep visible as an empty team.
            if live["walked"]:
                published["mission_team_indices"] = [
                    next(c["campaign_character"] for c in deployment["candidates"]
                         if c["pc_id"] == pc_id)
                    for pc_id in sorted(live["walked_selected"])
                ]
            else:
                published["mission_team_indices"] = []
            return {"sherwood_hud": {"deployment": published,
                                     "start_mission_enabled": True,
                                     "start_mission": {"x": 0, "y": 0,
                                                       "w": 10, "h": 10},
                                     "confirmation": "start_mission"}}

        def post(peer, name, path, body, description):
            if body == "UnselectAllPcs":
                live["selected"].clear()
            elif isinstance(body, dict) and "SelectPc" in body:
                live["selected"].add(body["SelectPc"]["pc_id"]["Pc"])
            elif isinstance(body, dict) and (
                    "CampaignSelectNextMission" in body
                    or "SetMenToBlazonConversionMode" in body):
                # Arm the scripted selection sweep ~25 frames out.
                if live["sweep_at_frame"] is None:
                    live["sweep_at_frame"] = live["frame"] + 25
            elif isinstance(body, dict) and "DispatchStartupMessage" in body \
                    and body["DispatchStartupMessage"].get("msg") == 1000:
                live["walk_posts"] += 1
                live["walked"] = True
                # The Robin-speech gather Move (Timer-expired, ~frame
                # 181 in-engine) interrupts the first deployment run
                # before zone entry: model it as an empty dispatch-time
                # snapshot on the first walk only, so a driver that
                # posts msg-1000 once and waits forever sees the H39
                # hang and a driver that re-posts after re-selecting
                # sees the admission land.
                if speech_eats_first_walk and live["walk_posts"] == 1:
                    live["walked_selected"] = set()
                else:
                    live["walked_selected"] = set(live["selected"])
            return {"ok": True}

        return answer, post

    def test_pseudo_composition_selects_convertible_peasants_not_quota(self):
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, track_post = self.tracking_answer(run, deployment)
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.compose_hq_mission_team(host, 2)
        selected = [body["SelectPc"]["pc_id"]["Pc"]
                    for _name, _path, body in posts
                    if isinstance(body, dict) and "SelectPc" in body]
        # Only the convertible peasants: Robin is a VIP here and the
        # playable required-character path never runs for a Pseudo.
        self.assertEqual(selected, [52, 53, 54, 55, 56, 57, 58, 59, 60])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_pseudo_team_composed", names)

    def test_pseudo_commit_resolves_through_blazon_branch_and_proves_state(self):
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, track_post = self.tracking_answer(run, deployment,
                                                  resolved=True)
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=2,
                               accessible_mission_indices=[2])
        sample = state(facts, map="sherwood")
        step = suite.campaign_walk_step(sample, "won")
        self.assertEqual(step["action"], "choose_next")
        self.assertEqual(step["mission_idx"], 2)
        clicks, keys = [], []

        def converted_key(display, name, evidence):
            # The Return that confirms the conversion is the boundary
            # between the unresolved and resolved campaign facts.
            keys.append(name)
            # `tracking_answer` closes over `live` in its own scope; flip
            # it through the answer mock's closure cell.
            for cell in answer.__closure__ or ():
                try:
                    value = cell.cell_contents
                except ValueError:
                    continue
                if isinstance(value, dict) and "converted" in value:
                    value["converted"] = True

        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  clicks.append((x, y))), \
                mock.patch.object(suite.input_worker, "client_key",
                                  converted_key):
            run.commit_choice(sample, step, host)
        # The playable launch sequence is never posted for a Pseudo:
        # blazon-off is what hung H39/H40. The msg-1000 walk IS posted —
        # in blazon mode it fills `mission_team_indices` through the
        # zone (`EnterZone` -> `AddPCToMissionTeam`), which is what the
        # conversion credits from; seat selection alone credits zero.
        bodies = [body for _name, _path, body in posts]
        self.assertNotIn({"SetMenToBlazonConversionMode": {"on": False}},
                         bodies)
        self.assertIn(
            {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}},
            bodies)
        self.assertIn({"SetMenToBlazonConversionMode": {"on": True}}, bodies)
        self.assertIn({"CampaignSelectNextMission": {"mission_idx": 2}},
                      bodies)
        # H39 @ ab4c81516: the commit/blazon scenes clear the seat
        # selection ~25 frames after those posts (fake sweep above), so
        # the driver must re-select the conversion team *after* blazon-on
        # settles and *before* msg-1000 reads the selection.
        blazon_at = bodies.index(
            {"SetMenToBlazonConversionMode": {"on": True}})
        deploy_at = bodies.index(
            {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}})
        reselects = [body for body in bodies[blazon_at:deploy_at]
                     if isinstance(body, dict) and "SelectPc" in body]
        self.assertEqual(
            [body["SelectPc"]["pc_id"]["Pc"] for body in reselects],
            [52, 53, 54, 55, 56, 57, 58, 59, 60])
        self.assertEqual(clicks, [(5, 5)])
        self.assertEqual(keys, ["Return"])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_pseudo_blazon_settled", names)
        self.assertIn("hq_pseudo_team_held", names)
        self.assertIn("hq_pseudo_team_admitted", names)
        self.assertIn("hq_pseudo_resolved", names)
        self.assertIn("campaign_pseudo_resolved", names)
        # No entry is ever bound for a level that never launched.
        self.assertEqual(run.choices, [])

    def test_pseudo_walk_eaten_by_robin_speech_is_reposted(self):
        # H39 in-engine @ ab4c81516: the Robin-speech gather Move
        # (Timer(50..249) expired at frame ~181) interrupts the first
        # deployment run (Normal-vs-Normal InterruptCurrent) before
        # zone entry; the peasant stops at the gather point. The fake
        # models the first msg-1000 snapshot as empty
        # (`speech_eats_first_walk`). The driver must re-post the walk
        # (bounded) and still prove the admission before clicking —
        # a one-shot post would hang to the deadline.
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, track_post = self.tracking_answer(
            run, deployment, resolved=True, speech_eats_first_walk=True)
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=2,
                               accessible_mission_indices=[2])
        sample = state(facts, map="sherwood")
        step = suite.campaign_walk_step(sample, "won")

        def converted_key(display, name, evidence):
            for cell in answer.__closure__ or ():
                try:
                    value = cell.cell_contents
                except ValueError:
                    continue
                if isinstance(value, dict) and "converted" in value:
                    value["converted"] = True

        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  None), \
                mock.patch.object(suite.input_worker, "client_key",
                                  converted_key):
            run.commit_choice(sample, step, host)
        bodies = [body for _name, _path, body in posts]
        walks = [body for body in bodies
                 if isinstance(body, dict)
                 and "DispatchStartupMessage" in body]
        self.assertEqual(len(walks), 2)
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_pseudo_deploy_reposted", names)
        self.assertIn("hq_pseudo_team_admitted", names)
        self.assertIn("hq_pseudo_resolved", names)

    def test_pseudo_readback_fails_fast_when_the_host_dies(self):
        # Evidence @ 5f9aea6fe018: the conversion fired, the host then
        # panicked (D36), and the Pseudo readback loop swallowed every
        # refused `/state` read for the full BARRIER_DEADLINE_S (90s)
        # before failing — twice per corpus run at jobs=2. A dead peer
        # publishes no further sample, so the loop must fail fast naming
        # the seat (require_live), never mask a stuck-but-alive host.
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, track_post = self.tracking_answer(run, deployment,
                                                  resolved=True)
        state_box = {"dead": False, "refused_reads": 0}

        def flaky_answer(peer, path, body, description):
            if state_box["dead"]:
                state_box["refused_reads"] += 1
                raise RuntimeError("connection refused")
            return answer(peer, path, body, description)

        run.answer = mock.Mock(side_effect=flaky_answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=2,
                               accessible_mission_indices=[2])
        sample = state(facts, map="sherwood")
        step = suite.campaign_walk_step(sample, "won")

        def converted_key(display, name, evidence):
            for cell in answer.__closure__ or ():
                try:
                    value = cell.cell_contents
                except ValueError:
                    continue
                if isinstance(value, dict) and "converted" in value:
                    value["converted"] = True

        def killing_key(display, name, evidence):
            converted_key(display, name, evidence)
            # The host dies the moment the confirmation Return lands
            # (the D36 panic shape): every later read is refused.
            state_box["dead"] = True

        host.alive = lambda: not state_box["dead"]
        host.exit_status = lambda: 101
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  None), \
                mock.patch.object(suite.input_worker, "client_key",
                                  killing_key):
            with self.assertRaises(suite.ScenarioDeadline) as caught:
                run.commit_choice(sample, step, host)
        self.assertIn("exited with status", str(caught.exception))
        # Fail-fast: the first refused read ends the loop, never the
        # full 90s/0.1s poll (900 iterations) the swallow loop burned.
        self.assertLess(state_box["refused_reads"], 50)

    def test_pseudo_selection_eaten_by_transition_is_reposted_and_proven(self):
        # H39 at 92e2d80cb: the 30 selects were posted while the previous
        # mission's snapshot transition was still in flight. The host
        # replaced the session channels at install, so the whole burst
        # vanished (`send_input` drops silently, HTTP still says ok), and
        # msg-1000 read an empty selection — team [] forever. The Pseudo
        # flow had no selection proof (required=[]), so nothing noticed.
        # Model the eat: the first select per PC is recorded but never
        # lands; the re-post (after the proof window) lands.
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, track_post = self.tracking_answer(run, deployment)
        run.answer = mock.Mock(side_effect=answer)
        posts = []
        eaten = set()

        def post(peer, name, path, body, description):
            if isinstance(body, dict) and "SelectPc" in body:
                pc_id = body["SelectPc"]["pc_id"]["Pc"]
                if pc_id not in eaten:
                    eaten.add(pc_id)
                    posts.append((name, path, body))
                    return {"ok": True}
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 0.3):
            run.compose_hq_mission_team(host, 2)
        selected = [body["SelectPc"]["pc_id"]["Pc"]
                    for _name, _path, body in posts
                    if isinstance(body, dict) and "SelectPc" in body]
        # Every convertible PC was posted twice: the eaten first burst
        # and the proof's partway re-post into the live session.
        self.assertEqual(selected,
                         [52, 53, 54, 55, 56, 57, 58, 59, 60] * 2)
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_selection_proof_select_reposted", names)
        self.assertIn("hq_mission_team_selected", names)

    def test_pseudo_selection_never_held_fails_before_deploy(self):
        # If even the re-post never holds (a genuine engine reject), the
        # composition must fail before any commit/blazon/deploy post —
        # reaching msg-1000 with an unproven selection is the H39 hang.
        run, host = self.bare_run()
        deployment = self.pseudo_deployment()
        answer, _track_post = self.tracking_answer(run, deployment)
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return {"ok": True}

        run.post = mock.Mock(side_effect=post)
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 0.3):
            with self.assertRaises(suite.ScenarioDeadline):
                run.compose_hq_mission_team(host, 2)

    def test_pseudo_without_published_facts_fails_closed_before_deploy(self):
        run, host = self.bare_run()
        deployment = self.pseudo_deployment(can_convert_merry_men=None)
        answer, track_post = self.tracking_answer(run, deployment)
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        self.assertIsNone(run.blazon_pseudo_facts(host, 2))
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=2,
                               accessible_mission_indices=[2])
        sample = state(facts, map="sherwood")
        step = suite.campaign_walk_step(sample, "won")
        with self.assertRaises(suite.ScenarioDeadline):
            with mock.patch.object(suite.time, "sleep"):
                run.commit_choice(sample, step, host)
        # Nothing was deployed: no select, no blazon mode, no walk.
        self.assertEqual(posts, [])


class CampaignWalkStepTest(unittest.TestCase):
    def test_walk_step_ends_then_answers(self):
        step = suite.campaign_walk_step(state(), "won")
        self.assertEqual(step["action"], "end_mission")
        self.assertEqual(step["result"], "won")

        page = suite.campaign_walk_step(
            state(presentation={"kind": debriefing_kind()}), "won")
        self.assertEqual(page["action"], "answer_page")
        self.assertEqual(page["result"], "Completed")
        self.assertEqual(page["kind"], debriefing_kind())

        lost = suite.campaign_walk_step(state(), "lost")
        self.assertEqual(lost["action"], "end_mission")
        self.assertEqual(lost["result"], "lost")
        lost_page = suite.campaign_walk_step(
            state(presentation={"kind": debriefing_kind("FinalDebriefing")}), "lost")
        self.assertEqual(lost_page["result"], "Restart")

    def test_walk_step_chooses_only_suggested_mission(self):
        facts = campaign_facts(current_mission=0, accessible_mission_indices=[2, 5],
                               suggested_choice=5, awaiting_choice=True)
        step = suite.campaign_walk_step(state(facts), "won")
        self.assertEqual(step["action"], "choose_next")
        self.assertEqual(step["mission_idx"], 5)
        self.assertEqual(step["suggested_choice"], 5)

        # The driver never falls back to the first accessible mission when the
        # game's suggestion is missing or outside its own accessible set.
        for suggestion in (None, 7):
            bad = campaign_facts(current_mission=0, accessible_mission_indices=[2, 5],
                                 suggested_choice=suggestion, awaiting_choice=True)
            step = suite.campaign_walk_step(state(bad), "won")
            self.assertEqual(step["action"], "error", suggestion)
            self.assertIn("suggested", step["reason"])

    def test_walk_step_stops_only_on_complete(self):
        self.assertNotEqual(suite.campaign_walk_step(state(), "won")["action"], "done")
        awaiting = campaign_facts(current_mission=0, suggested_choice=2,
                                  accessible_mission_indices=[2], awaiting_choice=True)
        self.assertNotEqual(suite.campaign_walk_step(state(awaiting), "won")["action"], "done")

        complete = campaign_facts(complete=True, mission_count=12)
        step = suite.campaign_walk_step(state(complete), "won")
        self.assertEqual(step["action"], "done")
        self.assertEqual(step["mission_count"], 12)
        # A page or a pending choice does not outrank the game's completion.
        step = suite.campaign_walk_step(
            state(complete, presentation={"kind": debriefing_kind()}), "won")
        self.assertEqual(step["action"], "done")

    def test_walk_step_reports_error_state_as_error(self):
        broken = [
            state(facts=None),
            state(multiplayer={"admission": "running", "desync_count": 1}),
            state(session_failed=True),
            state(error="budget expired"),
            state(campaign_facts(current_mission=0, awaiting_choice=True,
                                 suggested_choice=None, accessible_mission_indices=[2])),
        ]
        for sample in broken:
            with self.subTest(sample=sample):
                step = suite.campaign_walk_step(sample, "won")
                self.assertEqual(step["action"], "error")
                self.assertTrue(step["reason"])

    def test_walk_step_answers_only_a_debriefing_page(self):
        for variant in ("Debriefing", "FinalDebriefing"):
            kind = debriefing_kind(variant)
            step = suite.campaign_walk_step(state(presentation={"kind": kind}), "won")
            self.assertEqual(step["action"], "answer_page", variant)
            self.assertEqual(step["kind"], kind)
            self.assertIn("Completed", str(step))

        # A terminal notice, a mission-state confirmation or a legacy string
        # kind is not a debriefing: answering it with Completed would be refused
        # as TERMINAL_PAGE_ABSENT and loop until the action budget expired.
        for kind, name in (({"PopupText": {"text_id": 42}}, "PopupText"),
                           ({"MissionState": {"kind": "LeaveMissionNow"}}, "MissionState"),
                           ({"SherwoodReport": None}, "SherwoodReport"),
                           ("SherwoodReport", "SherwoodReport"), ({}, "{}")):
            step = suite.campaign_walk_step(
                state(presentation={"kind": kind}), "won")
            self.assertEqual(step["action"], "error", kind)
            self.assertIn("kind", step["reason"].lower())
            self.assertIn(name, step["reason"])

    def test_walk_decision_uses_the_published_sherwood_index(self):
        index = suite.campaign_hq_index(campaign_facts(sherwood_mission_idx=3))
        self.assertEqual(index, 3)
        # Only a legacy state that lacks the published key falls back.
        legacy = campaign_facts()
        legacy.pop("sherwood_mission_idx")
        self.assertEqual(suite.campaign_hq_index(legacy), 0)

        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.walk_last_idx = 3
        run.terminal_pending = []
        on_hq = state(campaign_facts(current_mission=3, sherwood_mission_idx=3))
        step = suite.campaign_walk_step(on_hq, "won")
        self.assertEqual(step["action"], "end_mission")
        self.assertFalse(run.walk_decision_ready(on_hq, step))

        in_mission = state(campaign_facts(current_mission=5, sherwood_mission_idx=3))
        self.assertTrue(run.walk_decision_ready(
            in_mission, suite.campaign_walk_step(in_mission, "won")))


class CampaignProofEvaluatorTest(unittest.TestCase):
    def record(self, *, complete=False, peer_facts=False, choices=(), mission_count=12):
        host = campaign_facts(complete=complete, mission_count=mission_count)
        samples = [({"seat": 0, "role": "host"}, state(host)),
                   ({"seat": 1, "role": "client"}, state(host if peer_facts else None))]
        return {"trace": samples, "latest": {0: state(host), 1: state(None)},
                "campaign_choices": list(choices), "texts": {}, "peers": [
                    {"seat": 0, "role": "host"}, {"seat": 1, "role": "client"}]}

    def test_campaign_complete_is_the_games_boundary_not_a_driver_count(self):
        expectation = {"assert": "campaign", "peers": [0]}
        ok, _, _ = suite.evaluate_expectation(expectation, self.record(complete=True))
        self.assertTrue(ok)
        ok, _, _ = suite.evaluate_expectation(expectation, self.record())
        self.assertFalse(ok)
        ok, _, _ = suite.evaluate_expectation(expectation,
                                              self.record(complete=True, peer_facts=True))
        self.assertFalse(ok)

    def test_choice_is_proved_only_when_entry_matches_suggestion_and_one_event(self):
        expectation = {"assert": "campaign-choice", "peers": [0]}
        good = {"seat": 0, "mission_idx": 3, "suggested_choice": 3, "entered_idx": 3,
                "game_event_count": 1, "game_event_seat": 0,
                "screen": {"map": "sherwood", "current_mission": 0,
                           "next_mission_idx": None, "awaiting_choice": True,
                           "accessible": [2, 3]}}
        ok, _, _ = suite.evaluate_expectation(expectation, self.record(choices=[good]))
        self.assertTrue(ok)
        for field, bad in (("entered_idx", 2), ("suggested_choice", 4),
                           ("game_event_count", 2), ("game_event_seat", 1), ("seat", 1)):
            broken = dict(good, **{field: bad})
            ok, _, _ = suite.evaluate_expectation(expectation, self.record(choices=[broken]))
            self.assertFalse(ok, field)
        # The derived `awaiting_choice` fact must come from a live HQ screen,
        # not from a mission map where a choice could not be committed.
        off_map = dict(good, screen=dict(good["screen"], current_mission=2,
                                         awaiting_choice=False))
        ok, _, _ = suite.evaluate_expectation(expectation, self.record(choices=[off_map]))
        self.assertFalse(ok)

    def test_choice_screen_uses_the_published_sherwood_index(self):
        expectation = {"assert": "campaign-choice", "peers": [0]}
        good = {"seat": 0, "mission_idx": 4, "suggested_choice": 4, "entered_idx": 4,
                "game_event_count": 1, "game_event_seat": 0,
                "screen": {"map": "sherwood", "current_mission": 3,
                           "sherwood_mission_idx": 3, "next_mission_idx": None,
                           "awaiting_choice": True, "accessible": [2, 4]}}
        ok, detail, _ = suite.evaluate_expectation(expectation, self.record(choices=[good]))
        self.assertTrue(ok, detail)
        # A HQ that moved off index zero is not a choice made off the map.
        off_map = dict(good, screen=dict(good["screen"], current_mission=0))
        ok, _, _ = suite.evaluate_expectation(expectation, self.record(choices=[off_map]))
        self.assertFalse(ok)

    def test_a_recorded_direct_handoff_proves_campaign_choice_honestly(self):
        expectation = {"assert": "campaign-choice", "peers": [0]}
        handoff = {
            "seat": 0, "kind": "handoff", "mission_idx": 30, "from_mission": 21,
            "suggested_choice": None, "entered_idx": 30,
            "game_event_count": 0, "game_event_seat": None,
            "screen": {"map": "nottingham", "current_mission": 30,
                       "sherwood_mission_idx": 21, "next_mission_idx": None,
                       "awaiting_choice": False, "accessible": []},
        }
        ok, detail, _ = suite.evaluate_expectation(expectation,
                                                   self.record(choices=[handoff]))
        self.assertTrue(ok, detail)
        # An invented order, a fabricated event, or an HQ screen that never
        # published awaiting_choice cannot satisfy the handoff proof.
        for field, bad in (("entered_idx", 31), ("from_mission", 30),
                           ("game_event_count", 1), ("mission_idx", 31)):
            broken = dict(handoff, **{field: bad})
            ok, _, _ = suite.evaluate_expectation(expectation,
                                                  self.record(choices=[broken]))
            self.assertFalse(ok, field)
        lying = dict(handoff, screen=dict(handoff["screen"], awaiting_choice=True))
        ok, _, _ = suite.evaluate_expectation(expectation,
                                              self.record(choices=[lying]))
        self.assertFalse(ok)

    def test_mission_count_comes_from_completed_missions_not_the_catalogue(self):
        expectation = {"assert": "mission", "peers": [0, 1], "count_from_campaign": True}
        record = self.record(mission_count=3)
        # The catalogue has three entries, but the game completed only two:
        # one mission is optional and never entered on this H12 path.
        record["trace"] = [
            ({"seat": seat, "role": "host" if seat == 0 else "client"},
             {"map": name,
              "campaign": campaign_facts(current_mission=index, mission_count=3,
                                         completed_mission_count=2)
              if seat == 0 else None})
            for seat in (0, 1)
            for index, name in enumerate(("sherwood", "leicester", "nottingham"))
        ]
        record["latest"] = {0: {"map": "nottingham"}, 1: {"map": "nottingham"}}
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["count"], 2)
        self.assertEqual(observed["source"], "campaign.completed_mission_count")
        # A catalogue-only count must not silently stand in for the completed
        # count: the row would then claim more missions than the game played.
        absent = campaign_facts(current_mission=1, mission_count=3)
        del absent["completed_mission_count"]
        record["trace"] = [(peer, dict(sample, campaign=absent))
                           for peer, sample in record["trace"]]
        ok, _, _ = suite.evaluate_expectation(expectation, record)
        self.assertFalse(ok)

    def test_mission_entry_counting_survives_repeated_maps(self):
        # H39 walked 35 completions over 9 distinct map files (missions share
        # maps; Sherwood recurs between every mission). Counting distinct
        # maps can never reach the completed count, so the honest metric is
        # mission ENTRIES: transitions of the published current mission into
        # a non-HQ mission, per seat. A fabricated run that never leaves one
        # map, or two seats on different missions, must still fail.
        expectation = {"assert": "mission", "peers": [0, 1], "count_from_campaign": True}
        # (map, current_mission) per step: HQ(0) between missions, missions
        # 21 and 30 both on distinct maps, then 21 again on a repeated map.
        steps = [("lincoln", 21), ("sherwood", 0), ("Nottingham", 30),
                 ("sherwood", 0), ("lincoln", 21), ("sherwood", 0),
                 ("Nottingham", 30)]
        trace = []
        for seat in (0, 1):
            for index, (name, current) in enumerate(steps):
                trace.append(({"seat": seat,
                               "role": "host" if seat == 0 else "client"},
                              {"map": name,
                               "campaign": campaign_facts(
                                   current_mission=current, mission_count=63,
                                   completed_mission_count=3)
                              if seat == 0 else None}))
        record = {"trace": trace,
                  "latest": {0: {"map": "Nottingham"}, 1: {"map": "Nottingham"}},
                  "campaign_choices": [], "texts": {},
                  "peers": [{"seat": 0, "role": "host"},
                            {"seat": 1, "role": "client"}]}
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertTrue(ok, detail)
        # Four arrivals are sampled (the last Nottingham repeats the map of
        # the second entry but is a new mission entry).
        self.assertEqual(observed["entered"], {0: 4, 1: 4}, detail)
        # Distinct-map counting would see only 2 non-HQ maps here.
        self.assertEqual(observed["count"], 3)
        # Sampling can miss brief HQ frames between missions (H39: 31
        # sampled entries for 35 completions), so entries prove presence
        # within a quarter-total slack while the host's completed count
        # stays the total. A seat left behind by whole missions still
        # fails: one entry against a claimed 40 is not sampling.
        behind = {"trace": [entry for entry in trace if entry[0]["seat"] == 0]
                  + [({"seat": 1, "role": "client"},
                      {"map": "sherwood", "campaign": None}),
                     ({"seat": 1, "role": "client"},
                      {"map": "lincoln", "campaign": None})],
                  "latest": {0: {"map": "lincoln"}, 1: {"map": "lincoln"}},
                  "campaign_choices": [], "texts": {}, "peers": record["peers"]}
        # Inflate the claimed total so the trailing seat is beyond slack.
        inflated = []
        for peer, sample in behind["trace"]:
            if peer["seat"] == 0 and isinstance(sample.get("campaign"), dict):
                sample = dict(sample, campaign=campaign_facts(
                    current_mission=(sample.get("campaign") or {}).get(
                        "current_mission", 0),
                    mission_count=63, completed_mission_count=40))
            inflated.append((peer, sample))
        behind["trace"] = inflated
        ok, detail, observed = suite.evaluate_expectation(expectation, behind)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["entered"][1], 1)


class H39BindingTest(unittest.TestCase):
    def test_H39_is_accepted_and_binds_the_campaign_walk_prover(self):
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])

        document = scenarios["H39"][1]
        self.assertEqual(document["walk"], "full-campaign")
        self.assertEqual(document["proves"], {
            "layer": "process", "runner": "scripts/validation/multiplayer_e2e.py"})

        expanded = scenario_corpus.expanded("H39", scenarios, defaults, contract)
        self.assertEqual(expanded["walk"], "full-campaign")
        tokens = {scenario_corpus.canonical(item) for item in expanded["expect"]}
        for token in ("campaign(peers=0,complete=true)",
                      "campaign-choice(peers=0)",
                      "mission(peers=0,1,count_from_campaign=true)",
                      "hash-equal(peers=1,every=25)",
                      "exit(peers=0,1,status=running)"):
            self.assertIn(token, tokens)

        run, _, refused = suite.select(scenarios)
        self.assertIn("H39", run)
        self.assertNotIn("H39", [item["id"] for item in refused])


class MidCampaignRejoinTest(unittest.TestCase):
    """H40: an identity-preserving guest rejoin staged by the walk's mission."""

    def run_with_facts(self, mission=3, *, hq=0, next_idx=None, page=None, guest_frame=100):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host_facts = campaign_facts(current_mission=mission, sherwood_mission_idx=hq,
                                    next_mission_idx=next_idx)
        host = state(host_facts, presentation=page, frame=100)
        guest = state(None, presentation=page, frame=guest_frame,
                      multiplayer={"admission": "running", "desync_count": 0,
                                   "begin_sim_frame": 0})
        run.latest = {0: host, 1: guest}
        run.trace = [({"seat": 0, "role": "host"}, host),
                     ({"seat": 1, "role": "client"}, guest)]
        run.peers = [types.SimpleNamespace(seat=0, alive=lambda: True),
                     types.SimpleNamespace(seat=1, alive=lambda: True)]
        run.rejoins = []
        run.faults = []
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.walk_last_idx = None
        run.activity = {0: (100, "running"), 1: (guest_frame, "running")}
        run.last_fault_at = 0.0
        return run

    def fault(self, threshold=2):
        return {"at": {"mission_index": threshold}, "peer": 1,
                "fault": "rejoin", "identity": "same"}

    def test_rejoin_fault_is_staged_by_the_walk_mission_index(self):
        run = self.run_with_facts(mission=1)
        self.assertFalse(run.due(self.fault()), "mission 1 is not mid-campaign")

        run = self.run_with_facts(mission=2)
        self.assertTrue(run.due(self.fault()))

        # A mission index greater than the threshold still fires: the fault
        # reads the live index, not a hardcoded launch or the threshold value.
        run = self.run_with_facts(mission=5)
        self.assertTrue(run.due(self.fault(threshold=2)))

        # The HQ is not a mission, and neither a pending committed choice nor a
        # presented page is a safe moment to drop the guest.
        run = self.run_with_facts(mission=0, next_idx=3)
        self.assertFalse(run.due(self.fault()))
        run = self.run_with_facts(mission=2, page={"kind": debriefing_kind()})
        self.assertFalse(run.due(self.fault()))
        run = self.run_with_facts(mission=2, guest_frame=None)
        self.assertFalse(run.due(self.fault()))

    def test_walk_does_not_end_a_fresh_mission_before_cursors_align(self):
        # H40: the rejoin fault only fires once cursors align mid-mission
        # (walk_last_idx != index, no presentation, cursors_aligned). The walk
        # must not end the mission at frame 0 while the guest is still ahead of
        # the rebuild, or it consumes the only window the fault has.
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        facts = campaign_facts(current_mission=2, sherwood_mission_idx=0)
        host = state(facts, frame=0)
        guest = state(None, frame=31, multiplayer={
            "admission": "running", "desync_count": 0, "begin_sim_frame": 0})
        run.latest = {0: host, 1: guest}
        run.peers = [types.SimpleNamespace(seat=0, alive=lambda: True),
                     types.SimpleNamespace(seat=1, alive=lambda: True)]
        run.terminal_pending = []
        run.walk_last_idx = 1
        step = {"action": "end_mission", "result": "won"}
        # Guest still ahead from the previous mission: not ready to end.
        self.assertFalse(run.walk_decision_ready(host, step),
                         "misaligned cursors must not let the walk end the mission")
        # Aligned, no page, live mission: the walk may end it (and the fault
        # had its chance on the same aligned tick).
        run.latest[1] = state(None, frame=0, multiplayer={
            "admission": "running", "desync_count": 0, "begin_sim_frame": 0})
        self.assertTrue(run.walk_decision_ready(host, step))

    def test_rejoin_records_the_live_index_before_the_drop(self):
        run = self.run_with_facts(mission=4)
        peer = types.SimpleNamespace(
            seat=1, role="client", name="peer1", signal=mock.Mock(),
            launch=mock.Mock(), exit_status=lambda: -9,
            process=types.SimpleNamespace(wait=mock.Mock()))
        run.await_rejoin = mock.Mock()
        run.rejoin(peer, self.fault())
        self.assertEqual(run.rejoins[0]["index_before"], 4)
        self.assertEqual(run.rejoins[0]["threshold"], 2)
        self.assertEqual(run.rejoins[0]["identity"], "same")
        peer.signal.assert_called_once()
        peer.launch.assert_called_once()
        run.await_rejoin.assert_called_once()
        event = run.events.event.call_args_list[0].kwargs
        self.assertEqual(event["fault"], "rejoin")
        self.assertEqual(event["mission_index"], 4)

    def test_rejoin_clears_the_pre_kill_sample_before_waiting(self):
        run = self.run_with_facts(mission=3)
        # The killed guest's last published state was fully admitted and had a
        # compared frame. It must not stand in for the replacement process.
        stale = state(None, frame=25, multiplayer={
            "admission": "running", "desync_count": 0,
            "begin_sim_frame": 0, "last_compared_hash_frame": 25})
        run.latest[1] = stale
        run.trace = [({"seat": 0, "role": "host"}, run.latest[0]),
                     ({"seat": 1, "role": "client"}, stale)]
        cursor_at_launch = len(run.trace)
        peer = types.SimpleNamespace(
            seat=1, role="client", name="peer1", signal=mock.Mock(),
            launch=mock.Mock(), exit_status=lambda: -9,
            process=types.SimpleNamespace(wait=mock.Mock()))

        observed, boundaries = [], iter((50, 75, 100))

        def poll():
            observed.append(run.latest.get(1))
            if len(observed) < 2:
                return  # the replacement has not published a frame yet
            frame = next(boundaries, None)
            if frame is None:
                return
            fresh = state(None, frame=frame, multiplayer={
                "admission": "running", "desync_count": 0,
                "begin_sim_frame": 1, "last_compared_hash_frame": frame})
            run.latest[1] = fresh
            run.trace.append(({"seat": 1, "role": "client"}, fresh))

        run.poll = poll
        with mock.patch.object(suite, "SESSION_DEADLINE_S", 0.4), \
                mock.patch.object(suite, "BARRIER_DEADLINE_S", 0.4):
            run.rejoin(peer, self.fault())

        self.assertIsNone(observed[0], "the dead guest's pre-kill sample survived the kill")
        row = run.rejoins[0]
        self.assertEqual(row["trace_cursor_after"], cursor_at_launch)
        self.assertEqual(row["index_after"], 3)
        self.assertIn(row["hash_boundary_after"], (75, 100))

    def test_campaign_rejoin_is_a_settle_promise(self):
        self.assertIn("campaign-rejoin", suite.POSITIVE_ASSERTIONS)

    def test_a_guest_campaign_fact_is_logged_as_a_slot_write(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            peer = types.SimpleNamespace(seat=1, name="peer1", role="client",
                                         samples=root / "peer1.jsonl", log=root / "peer1.log")
            peer.log.write_text("")
            run = suite.ScenarioRun.__new__(suite.ScenarioRun)
            run.events = types.SimpleNamespace(started=0.0)
            run.trace, run.latest = [], {}
            run.terminal_page_seen, run.pages_seen = False, set()
            run.debriefing_pages_seen = set()
            # A guest that publishes campaign facts has written its own copy of
            # the campaign — the log needle the H40 row forbids.
            run.sample(peer, state(campaign_facts(current_mission=3)))
            self.assertIn("guest campaign slot write", peer.log.read_text())


def rejoin_record(**changes):
    rejoin = {
        "seat": 1, "identity": "same", "threshold": 2,
        "index_before": 3, "index_after": 3, "hq_index": 0,
        "trace_cursor_before": 2, "guest_campaign_leak": False,
        "hash_boundary_after": 50,
    }
    rejoin.update(changes)
    def guest(frame):
        return state(None, frame=frame, multiplayer={
            "admission": "running", "desync_count": 0,
            "begin_sim_frame": 0, "last_compared_hash_frame": frame})

    trace = [
        ({"seat": 0, "role": "host"}, state(campaign_facts(current_mission=3), frame=0)),
        ({"seat": 1, "role": "client"}, guest(0)),
    ]
    for frame in (25, 50, 75, 100):
        trace.append(({"seat": 0, "role": "host"},
                      state(campaign_facts(current_mission=3), frame=frame)))
        trace.append(({"seat": 1, "role": "client"}, guest(frame)))
    return {"trace": trace, "rejoins": [rejoin], "texts": {},
            "peers": [{"seat": 0, "role": "host"}, {"seat": 1, "role": "client"}],
            "latest": {0: state(campaign_facts(current_mission=3)),
                       1: state(None, frame=100)}}


class RejoinEvaluatorTest(unittest.TestCase):
    expectation = {"assert": "campaign-rejoin", "peers": [1], "min_index": 2, "every": 25}

    def test_same_index_and_hash_agreement_after_return(self):
        ok, detail, observed = suite.evaluate_expectation(self.expectation, rejoin_record())
        self.assertTrue(ok, detail)
        self.assertEqual(observed["rejoins"][0]["drop_index"], 3)
        self.assertEqual(observed["rejoins"][0]["resume_index"], 3)

    def test_no_rejoin_at_mission_one_or_a_forked_return(self):
        for field, value in (("index_before", 1), ("index_after", 2),
                             ("identity", "fresh"), ("hash_boundary_after", None),
                             ("guest_campaign_leak", True)):
            with self.subTest(field=field):
                ok, detail, _ = suite.evaluate_expectation(
                    self.expectation, rejoin_record(**{field: value}))
                self.assertFalse(ok, detail)

        empty = rejoin_record()
        empty["rejoins"] = []
        ok, _, _ = suite.evaluate_expectation(self.expectation, empty)
        self.assertFalse(ok)

    def test_hash_divergence_after_the_return_fails_the_rejoin(self):
        record = rejoin_record()
        for peer, sample in record["trace"]:
            if peer["seat"] == 1 and sample["frame"] == 100:
                sample["multiplayer"]["desync_count"] = 1
        ok, detail, _ = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)


def hash_chain_sample(seat, frame, *, compared, desync=0, generation=0, role=None):
    """One `/state` sample with a compared hash boundary (a chain tick)."""
    multiplayer = {
        "admission": "running",
        "desync_count": desync,
        "begin_sim_frame": generation,
        "last_compared_hash_frame": compared,
    }
    return ({"seat": seat, "role": role or ("host" if seat == 0 else "client")},
            state(None, frame=frame, multiplayer=multiplayer))


def hash_chain_record(*, desync_at=None, transition_at=75):
    """One whole-run trace: a 25-frame chain with a snapshot transition at 75.

    The host publishes no compared hash; only the joining client does. A new
    simulation generation begins at `transition_at`, which is the run's
    transition snapshot. `desync_at` plants an engine desync at one tick.
    """
    trace = []
    for frame in (0, 25, 50, 75, 100, 125):
        generation = 0 if frame < transition_at else transition_at
        trace.append(({"seat": 0, "role": "host"},
                      state(None, frame=frame, multiplayer={
                          "admission": "running", "desync_count": 0,
                          "begin_sim_frame": generation})))
        trace.append(hash_chain_sample(1, frame, compared=frame,
                                       desync=1 if desync_at == frame else 0,
                                       generation=generation))
    return {"trace": trace, "latest": trace[-1][1],
            "peers": [{"seat": 0, "role": "host"}, {"seat": 1, "role": "client"}],
            "texts": {}, "rejoins": []}


class HashChainEvaluatorTest(unittest.TestCase):
    """One continuous hash chain across the whole run, transitions included."""

    expectation = {"assert": "hash-chain", "every": 25, "include_transitions": True}

    def test_a_continuous_chain_including_the_transition_passes(self):
        ok, detail, observed = suite.evaluate_expectation(
            self.expectation, hash_chain_record())
        self.assertTrue(ok, detail)
        self.assertEqual(observed["ticks"], [0, 25, 50, 75, 100, 125])
        self.assertGreaterEqual(observed["transitions"], 1)
        self.assertIsNone(observed["first_disagreeing_tick"])

    def test_a_mid_run_mismatch_names_the_first_disagreeing_tick(self):
        ok, detail, observed = suite.evaluate_expectation(
            self.expectation, hash_chain_record(desync_at=50))
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 50)
        self.assertIn("tick 50", detail)

    def test_a_mismatch_at_a_transition_snapshot_is_in_the_chain(self):
        ok, detail, observed = suite.evaluate_expectation(
            self.expectation, hash_chain_record(desync_at=75))
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 75)
        self.assertTrue(observed["transitions"] >= 1)
        self.assertIn("transition tick 75", detail)

    def test_a_null_to_integer_generation_is_not_a_handoff(self):
        # `begin_sim_frame` is null until the first BeginSim. A single-mission
        # run's null -> int change is that mission's start, not a snapshot
        # transition; the whole-run chain must refuse it.
        trace = [hash_chain_sample(1, frame, compared=frame, generation=generation)
                 for frame, generation in ((0, None), (25, None), (50, 0),
                                           (75, 0), (100, 0))]
        record = {"trace": trace, "peers": [{"seat": 1, "role": "client"}],
                  "texts": {}}
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["transitions"], 0)
        self.assertIn("handoff", detail)

        # A run that never left the pre-BeginSim state proves even less.
        record["trace"] = [hash_chain_sample(1, frame, compared=frame, generation=None)
                           for frame in (0, 25, 50)]
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)

    def test_a_cumulative_desync_is_attributed_only_to_the_increasing_tick(self):
        # `desync_count` is cumulative, so every later sample still reports the
        # one desync. Only the sample where the counter increased is the
        # disagreeing tick; later ticks must not be labelled as desyncs.
        trace = [hash_chain_sample(1, frame, compared=frame,
                                   desync=0 if frame < 50 else 1,
                                   generation=0 if frame < 75 else 75)
                 for frame in (0, 25, 50, 75, 100, 125)]
        record = {"trace": trace, "peers": [{"seat": 1, "role": "client"}],
                  "texts": {}}
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 50)
        self.assertIn("desync at tick 50", detail)
        for later in (75, 100, 125):
            self.assertNotIn(f"desync at tick {later}", detail)
            self.assertNotIn(f"transition tick {later}", detail)

    def test_a_desync_on_the_first_sample_is_attributed_not_dropped(self):
        # A session cut/rejoin starts a fresh counter series. A desync already
        # visible on that series' first sample has no earlier sample to compare
        # against, but it must still name a disagreeing tick rather than be
        # silently ignored.
        trace = [hash_chain_sample(1, frame, compared=frame,
                                   desync=1 if frame == 0 else 2,
                                   generation=0 if frame < 75 else 75)
                 for frame in (0, 25, 50, 75, 100, 125)]
        record = {"trace": trace, "peers": [{"seat": 1, "role": "client"}],
                  "texts": {}}
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 0)
        self.assertEqual(observed["unattributed_first_sample"], {1: [0]})
        self.assertIn("first sample of a counter series", detail)
        # A counter drop mid-run also starts a new series: the increase after
        # the cut is attributed, not hidden behind the old cumulative value.
        trace = [hash_chain_sample(1, frame, compared=frame,
                                   desync=(0 if frame == 0 else
                                           3 if frame == 25 else
                                           0 if frame == 50 else
                                           1 if frame == 75 else 1),
                                   generation=0 if frame < 100 else 100)
                 for frame in (0, 25, 50, 75, 100, 125)]
        record["trace"] = trace
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 25)
        self.assertIn("desync at tick 75", detail)
        self.assertEqual(observed["unattributed_first_sample"], {})

    def test_a_wide_step_with_enough_frame_advance_is_tolerated(self):
        # The cadence tolerance already used by `hash_cadence`: a step wider
        # than `every` is honest when the peer advanced too far for the
        # boundary to have been sampled in between.
        record = {"trace": [hash_chain_sample(1, 0, compared=0, generation=0),
                            hash_chain_sample(1, 50, compared=50, generation=0)],
                  "peers": [{"seat": 1, "role": "client"}], "texts": {}}
        expectation = {"assert": "hash-chain", "every": 25,
                       "include_transitions": False}
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["ticks"], [0, 50])

    def test_the_observed_seats_field_names_seats_not_ticks(self):
        _, detail, observed = suite.evaluate_expectation(
            self.expectation, hash_chain_record(desync_at=50))
        self.assertEqual(observed["seats"], [1], detail)

    def test_the_detail_states_the_proxy_limitation(self):
        _, detail, _ = suite.evaluate_expectation(
            self.expectation, hash_chain_record())
        self.assertIn("proxy", detail.lower())
        self.assertIn("no reported desync", detail.lower())

    def test_a_campaign_handoff_with_repeated_begin_sim_zero_passes_on_the_host(self):
        trace = []
        for frame in (0, 25, 50, 75, 100):
            trace.append(({"seat": 0, "role": "host"},
                          state(campaign_facts(current_mission=21, completed_mission_count=0),
                                frame=frame, map="lincoln", multiplayer={
                                    "admission": "running", "desync_count": 0,
                                    "begin_sim_frame": 0, "last_compared_hash_frame": None})))
            trace.append(({"seat": 1, "role": "client"},
                          state(None, frame=frame, map="lincoln", multiplayer={
                              "admission": "running", "desync_count": 0,
                              "begin_sim_frame": 0,
                              "last_compared_hash_frame": None if frame == 0 else frame})))
        trace.append(({"seat": 0, "role": "host"},
                      state(campaign_facts(current_mission=30, completed_mission_count=1),
                            frame=0, map="Nottingham", multiplayer={
                                "admission": "host_waiting_for_begin", "desync_count": 0,
                                "begin_sim_frame": None, "last_compared_hash_frame": None})))
        for frame in range(18):
            trace.append(({"seat": 0, "role": "host"},
                          state(campaign_facts(current_mission=30, completed_mission_count=1),
                                frame=frame, map="Nottingham", multiplayer={
                                    "admission": "running", "desync_count": 0,
                                    "begin_sim_frame": 0, "last_compared_hash_frame": None})))
            trace.append(({"seat": 1, "role": "client"},
                          state(None, frame=frame, map="Nottingham", multiplayer={
                              "admission": "waiting_for_start" if frame == 0 else "running",
                              "desync_count": 0, "begin_sim_frame": 0,
                              "last_compared_hash_frame": 0})))
        record = {"trace": trace, "peers": [{"seat": 0, "role": "host"},
                                            {"seat": 1, "role": "client"}],
                  "texts": {}}
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["transitions"], 2)
        self.assertEqual(observed["ticks"], [0, 25, 50, 75, 100])

    def test_a_campaign_handoff_with_repeated_begin_sim_zero_passes_on_the_client(self):
        trace = []
        for frame, compared in ((0, None), (25, 25), (50, 50), (75, 75), (100, 100)):
            trace.append(hash_chain_sample(
                1, frame, compared=compared, generation=0,
                role="client") if compared is not None else
                ({"seat": 1, "role": "client"},
                 state(None, frame=frame, map="lincoln", multiplayer={
                     "admission": "running", "desync_count": 0,
                     "begin_sim_frame": 0, "last_compared_hash_frame": None})))
        trace.append(({"seat": 1, "role": "client"},
                      state(None, frame=0, map="Nottingham", multiplayer={
                          "admission": "waiting_for_start", "desync_count": 0,
                          "begin_sim_frame": 0, "last_compared_hash_frame": 0})))
        for frame in range(1, 19):
            trace.append(({"seat": 1, "role": "client"},
                          state(None, frame=frame, map="Nottingham", multiplayer={
                              "admission": "running", "desync_count": 0,
                              "begin_sim_frame": 0, "last_compared_hash_frame": 0})))
        record = {
            "trace": trace,
            "peers": [{"seat": 1, "role": "client"}],
            "texts": {},
            "campaign_choices": [{
                "seat": 0, "kind": "handoff", "mission_idx": 30,
                "entered_idx": 30, "from_mission": 21,
                "screen": {"map": "Nottingham", "current_mission": 30},
            }],
        }
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["transitions"], 1)
        self.assertEqual(observed["ticks"], [0, 25, 50, 75, 100])

    def test_a_desync_in_the_second_campaign_mission_names_the_transition_tick(self):
        trace = []
        for frame, compared in ((0, None), (25, 25), (50, 50), (75, 75), (100, 100)):
            trace.append(({"seat": 1, "role": "client"},
                          state(None, frame=frame, map="lincoln", multiplayer={
                              "admission": "running", "desync_count": 0,
                              "begin_sim_frame": 0,
                              "last_compared_hash_frame": compared})))
        trace.append(({"seat": 1, "role": "client"},
                      state(None, frame=0, map="Nottingham", multiplayer={
                          "admission": "waiting_for_start", "desync_count": 1,
                          "begin_sim_frame": 0, "last_compared_hash_frame": 0})))
        for frame in range(1, 19):
            trace.append(({"seat": 1, "role": "client"},
                          state(None, frame=frame, map="Nottingham", multiplayer={
                              "admission": "running", "desync_count": 1,
                              "begin_sim_frame": 0, "last_compared_hash_frame": 0})))
        record = {
            "trace": trace,
            "peers": [{"seat": 1, "role": "client"}],
            "texts": {},
            "campaign_choices": [{
                "seat": 0, "kind": "handoff", "mission_idx": 30,
                "entered_idx": 30, "from_mission": 21,
                "screen": {"map": "Nottingham", "current_mission": 30},
            }],
        }
        ok, detail, observed = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)
        self.assertEqual(observed["first_disagreeing_tick"], 0)
        self.assertIn("transition tick 0", detail)

    def test_sparse_sampling_is_not_a_cadence_gap(self):
        # H39 proof-7ea shape: the peer's driver polls rarely during the long
        # Sherwood free-run, so consecutive samples observe compared frames
        # 1075 then 1125 (peer advanced 48 frames between those two samples)
        # while every compared boundary the peer DID observe is consecutive
        # within its generation. The merged-tick step rule blamed the sparse
        # sampling cadence, not agreement. The honest check is per-seat,
        # per-generation consecutiveness of observed compared frames plus the
        # existing sampling-frame bound (`_generation_cadence`): a step wider
        # than `every` between two observed boundaries of one series fails
        # only when the peer advanced less than two boundaries between the
        # samples that observed them.
        trace = [hash_chain_sample(1, 0, compared=0, generation=0),
                 hash_chain_sample(1, 25, compared=25, generation=0),
                 hash_chain_sample(1, 50, compared=50, generation=0),
                 # Sparse poll: compared jumps 50 -> 125 (three boundaries)
                 # while the peer advanced 100 frames between samples —
                 # the intermediate boundaries could not have been sampled.
                 hash_chain_sample(1, 150, compared=125, generation=0),
                 hash_chain_sample(1, 175, compared=150, generation=0)]
        record = {"trace": trace, "peers": [{"seat": 1, "role": "client"}],
                  "texts": {}}
        expectation = {"assert": "hash-chain", "every": 25,
                       "include_transitions": False}
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["ticks"], [0, 25, 50, 125, 150])
        # The same wide step with a small frame advance is a real gap: the
        # peer sat between the boundaries long enough to observe them.
        tight = [hash_chain_sample(1, 0, compared=0, generation=0),
                 hash_chain_sample(1, 25, compared=25, generation=0),
                 hash_chain_sample(1, 50, compared=50, generation=0),
                 hash_chain_sample(1, 75, compared=125, generation=0)]
        record["trace"] = tight
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertFalse(ok, detail)

    def test_hash_chain_token_is_verbatim(self):
        self.assertEqual(scenario_corpus.canonical(self.expectation),
                         "hash-chain(every=25,include_transitions=true)")

    def test_the_full_walk_rows_bind_the_hash_chain(self):
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        token = scenario_corpus.canonical(self.expectation)
        for identifier in ("H39", "H40"):
            expanded = scenario_corpus.expanded(identifier, scenarios, defaults, contract)
            self.assertIn(token, {scenario_corpus.canonical(item)
                                  for item in expanded["expect"]}, identifier)


class H40BindingTest(unittest.TestCase):
    def test_H40_is_accepted_and_binds_the_mid_campaign_rejoin_prover(self):
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])

        document = scenarios["H40"][1]
        self.assertEqual(document["walk"], "full-campaign")
        self.assertEqual(document["proves"], {
            "layer": "process", "runner": "scripts/validation/multiplayer_e2e.py"})
        self.assertEqual(document["faults"], [
            {"at": {"mission_index": 2}, "peer": 1, "fault": "rejoin", "identity": "same"}])

        expanded = scenario_corpus.expanded("H40", scenarios, defaults, contract)
        tokens = {scenario_corpus.canonical(item) for item in expanded["expect"]}
        for token in ("campaign-rejoin(peers=1,min_index=2,every=25)",
                      "hash-equal(peers=1,every=25)",
                      "log(absent=guest campaign slot write,count=0)"):
            self.assertIn(token, tokens)

        run, _, refused = suite.select(scenarios)
        self.assertIn("H40", run)
        self.assertNotIn("H40", [item["id"] for item in refused])


def session_row(index, *, identifier="session-1", slot="installs/host",
                assignments=None, guest_save_writes=0, launches=None,
                guest_campaign_leak=False):
    """One CP03-shaped session record staged by the process driver."""
    return {
        "id": identifier,
        "slot": slot,
        "mission_index": index,
        "assignments": assignments or {"0": ["host", "host"], "1": ["client", "peer1"]},
        "guest_save_writes": guest_save_writes,
        "launches": launches or {"0": [1, 2], "1": [1, 2]},
        "guest_campaign_leak": guest_campaign_leak,
    }


def two_session_record(first=None, second=None):
    return {
        "sessions": [first or session_row(1, launches={"0": [1], "1": [1]}),
                     second or session_row(2, identifier="session-2",
                                           launches={"0": [2], "1": [2]})],
        "trace": [], "texts": {}, "peers": [
            {"seat": 0, "role": "host"}, {"seat": 1, "role": "client"}],
        "latest": {},
    }


class TwoSessionResumeTest(unittest.TestCase):
    """H41: a real process boundary with one host slot and one roster."""

    expectation = {"assert": "campaign-resume", "peers": [0, 1],
                   "min_index": 1, "guest_saves": 0}

    def test_two_process_runs_keep_the_slot_roster_and_progress(self):
        ok, detail, observed = suite.evaluate_expectation(self.expectation, two_session_record())
        self.assertTrue(ok, detail)
        self.assertEqual(observed["mission_indices"], [1, 2])
        self.assertEqual(observed["sessions"], 2)

    def test_one_session_or_a_changed_slot_or_roster_is_not_a_resume(self):
        record = two_session_record()
        record["sessions"] = record["sessions"][:1]
        ok, detail, _ = suite.evaluate_expectation(self.expectation, record)
        self.assertFalse(ok, detail)

        for field, bad in (("slot", "installs/other-host"),
                           ("assignments", {"0": ["host", "host"], "1": ["client", "new-peer"]}),
                           ("guest_save_writes", 1),
                           ("guest_campaign_leak", True),
                           ("mission_index", 0),
                           ("launches", {"0": [1], "1": [1]})):
            with self.subTest(field=field):
                overrides = {field: bad}
                index = overrides.pop("mission_index", 2)
                second = session_row(index, identifier="session-2", **overrides)
                ok, detail, _ = suite.evaluate_expectation(
                    self.expectation, two_session_record(second=second))
                self.assertFalse(ok, detail)

    def test_a_resume_below_the_cut_index_is_not_a_resume(self):
        expectation = dict(self.expectation, min_index=2)
        ok, detail, _ = suite.evaluate_expectation(expectation, two_session_record())
        self.assertFalse(ok, detail)

    def test_the_session_cut_stops_both_processes_and_relaunches_them(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host_facts = campaign_facts(current_mission=1)
        host = state(host_facts, frame=100)
        guest = state(None, frame=100)
        run.latest = {0: host, 1: guest}
        run.trace = [({"seat": 0, "role": "host"}, host),
                     ({"seat": 1, "role": "client"}, guest)]
        run.expanded = {"walk": "two-session", "terminal": None}
        run.sessions = []
        run.pages_seen = set()
        run.terminal_page_seen = False
        run.terminal_pending = []
        run.terminals = []
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.events_cursor = 0
        run.choices = []
        run.save_baseline = {1: []}
        run.connect = {"address": "same-lobby"}
        run.await_session_resume = mock.Mock()
        run.wait = mock.Mock(return_value=run.connect)
        peers = []
        for seat, name, role in ((0, "host", "host"), (1, "peer1", "client")):
            peers.append(types.SimpleNamespace(
                seat=seat, name=name, role=role, install=Path(f"/installs/{name}"),
                launches=1, signal=mock.Mock(), launch=mock.Mock(),
                process=types.SimpleNamespace(wait=mock.Mock()),
                exit_status=lambda: -9, alive=lambda: False))
        run.peers = peers

        run.session_cut({"at": {"mission_index": 1}, "peer": 0,
                         "fault": "session-cut"})
        self.assertEqual(len(run.sessions), 1)
        row = run.sessions[0]
        self.assertEqual(row["id"], "session-1")
        self.assertEqual(row["mission_index"], 1)
        self.assertEqual(row["slot"], "/installs/host")
        self.assertEqual(row["guest_save_writes"], 0)
        for peer in peers:
            peer.signal.assert_called_once()
            peer.launch.assert_called_once()
        run.await_session_resume.assert_called_once_with(row)

    def test_guest_key_config_writes_are_not_campaign_slot_writes(self):
        """H41: root-level guest config files are not campaign save slots."""
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            saves = root / "saves"
            (saves / "Profile_000").mkdir(parents=True)
            (saves / "profiles.json").write_text("{}")
            run = suite.ScenarioRun.__new__(suite.ScenarioRun)
            run.peers = [
                types.SimpleNamespace(seat=0, name="host", install=root),
                types.SimpleNamespace(seat=1, name="peer1", install=root),
            ]
            run.save_baseline = {
                1: ["Profile_000/saves.json", "profiles.json"],
            }
            self.assertEqual(run.count_guest_save_writes(), 0)
            (saves / "keyconfigs.json").write_text("{}")
            (saves / "spellforge-trust.json").write_text("{}")
            self.assertEqual(run.count_guest_save_writes(), 0)
            (saves / "Profile_000" / "Restart.json").write_text("{}")
            self.assertEqual(run.count_guest_save_writes(), 1)

    def test_the_token_and_H41_binding_are_verbatim(self):
        expectation = self.expectation
        self.assertEqual(scenario_corpus.canonical(expectation),
                         "campaign-resume(peers=0,1,min_index=1,guest_saves=0)")
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        document = scenarios["H41"][1]
        self.assertEqual(document["walk"], "two-session")
        expanded = scenario_corpus.expanded("H41", scenarios, defaults, contract)
        self.assertIn(scenario_corpus.canonical(expectation),
                      {scenario_corpus.canonical(item) for item in expanded["expect"]})
        fault_verbs = {fault["fault"] for fault in expanded["faults"]}
        self.assertIn("session-cut", fault_verbs)
        run, _, refused = suite.select(scenarios)
        self.assertIn("H41", run)
        self.assertNotIn("H41", [item["id"] for item in refused])


def terminal_row(action="restart", seat=0, *, mission=1, settle_s=4.0, budget_s=30,
                 pages=None, pages_shown=(0, 1)):
    """One CP04-shaped terminal record staged by the process driver."""
    return {
        "mission_index": mission,
        "action": action,
        "pressed_by": seat,
        "settle_s": settle_s,
        "budget_s": budget_s,
        "pages": pages or {"0": "gone", "1": "gone"},
        "pages_shown": list(pages_shown),
    }


def terminal_record(action="restart", rows=None):
    return {
        "terminals": rows if rows is not None else [
            terminal_row(action, 0), terminal_row(action, 1)],
        "trace": [], "texts": {}, "peers": [
            {"seat": 0, "role": "host"}, {"seat": 1, "role": "client"}],
        "latest": {},
    }


class TerminalMatrixTest(unittest.TestCase):
    """H42-H45: either seat may press, but the row names the bounded settle."""

    expectation = {"assert": "terminal-matrix", "peers": [0, 1],
                   "action": "restart", "budget_s": 30}

    def test_both_seats_settle_inside_the_bound(self):
        ok, detail, observed = suite.evaluate_expectation(self.expectation,
                                                          terminal_record())
        self.assertTrue(ok, detail)
        self.assertEqual(observed["combinations"], 2)
        self.assertEqual(observed["slowest_settle_s"], 4.0)

    def test_a_missing_seat_or_an_unbounded_or_unsettled_page_fails(self):
        single = terminal_record(rows=[terminal_row("restart", 0)])
        ok, detail, _ = suite.evaluate_expectation(self.expectation, single)
        self.assertFalse(ok, detail)

        for field, bad in (("settle_s", 31), ("budget_s", 2),
                           ("pages", {"0": "gone", "1": "shown"}),
                           ("pages_shown", [0])):
            with self.subTest(field=field):
                row = terminal_row("restart", 1, **{field: bad})
                ok, detail, _ = suite.evaluate_expectation(
                    self.expectation, terminal_record(rows=[
                        terminal_row("restart", 0), row]))
                self.assertFalse(ok, detail)

    def test_a_duplicate_press_cannot_prove_two_seats(self):
        rows = [terminal_row("restart", 0), terminal_row("restart", 0)]
        ok, detail, _ = suite.evaluate_expectation(self.expectation, terminal_record(rows=rows))
        self.assertFalse(ok, detail)

    def test_a_press_waits_for_both_pages_with_a_bound(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.peers = [types.SimpleNamespace(seat=0), types.SimpleNamespace(seat=1)]
        run.expanded = {"terminal": "restart", "faults": [], "resolve": []}
        run.pages_seen = {0, 1}
        run.debriefing_pages_seen = {0, 1}
        run.last_fault_at = 0.0
        run.terminal_page_seen = True
        import time
        pending = {"mission_index": 1, "action": "restart", "pressed_by": 0,
                   "pressed_at": time.monotonic() - 1.0, "budget_s": 30}
        run.terminal_pending = [dict(pending)]
        run.terminals = []
        run.events = types.SimpleNamespace(event=mock.Mock())
        # A page still present on one seat never settles: the wait must fail
        # with a deadline naming the action, seat and budget, not succeed on
        # the press alone.
        page = {"kind": debriefing_kind()}
        run.latest = {0: state(None, presentation=None),
                      1: state(None, presentation=page)}
        run.poll = mock.Mock()
        with mock.patch.object(suite, "TERMINAL_SETTLE_BUDGET_S", 0.3):
            with self.assertRaises(suite.ScenarioDeadline) as caught:
                run.settle_terminals()
        self.assertIn("restart", str(caught.exception))
        self.assertIn("30", str(caught.exception))
        self.assertEqual(run.terminals, [])

        # When both seats leave the page, the same wait records the outcome.
        run.terminal_pending = [dict(pending, pressed_at=time.monotonic())]

        def clear_pages():
            run.latest[1] = state(None, presentation=None)

        run.poll = mock.Mock(side_effect=clear_pages)
        run.poll()
        run.settle_terminals()
        self.assertEqual(run.terminals[0]["action"], "restart")
        self.assertEqual(run.terminals[0]["pages"], {"0": "gone", "1": "gone"})
        self.assertLessEqual(run.terminals[0]["settle_s"], 30)

    def test_tokens_and_H42_to_H45_bind_the_four_actions(self):
        for identifier, action in (("H42", "continue"), ("H43", "restart"),
                                   ("H44", "next"), ("H45", "abort")):
            with self.subTest(identifier=identifier):
                expectation = {"assert": "terminal-matrix", "peers": [0, 1],
                               "action": action, "budget_s": 30}
                self.assertEqual(
                    scenario_corpus.canonical(expectation),
                    f"terminal-matrix(peers=0,1,action={action},budget_s=30)")
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        for identifier, action in (("H42", "continue"), ("H43", "restart"),
                                   ("H44", "next"), ("H45", "abort")):
            document = scenarios[identifier][1]
            self.assertEqual(document["terminal"], action, identifier)
            expanded = scenario_corpus.expanded(identifier, scenarios, defaults, contract)
            self.assertEqual(expanded["terminal"], action, identifier)
            self.assertIn(f"terminal-matrix(peers=0,1,action={action},budget_s=30)",
                          {scenario_corpus.canonical(item) for item in expanded["expect"]},
                          identifier)
        run, _, refused = suite.select(scenarios)
        for identifier in ("H42", "H43", "H44", "H45"):
            self.assertIn(identifier, run)
            self.assertNotIn(identifier, [item["id"] for item in refused])

    def test_terminal_rows_stage_the_parent_mission_result_that_opens_their_page(self):
        """A terminal row with no fault never opens the page its action answers."""
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        expected = {"H42": "won", "H43": "aborted", "H44": "won", "H45": "aborted"}
        for identifier, result in expected.items():
            with self.subTest(identifier=identifier):
                document = scenarios[identifier][1]
                expanded = scenario_corpus.expanded(identifier, scenarios, defaults, contract)
                faults = expanded["faults"]
                self.assertEqual(
                    [fault["fault"] for fault in faults], ["mission-result"], identifier)
                self.assertEqual(faults[0]["at"], {"frame": 40}, identifier)
                self.assertEqual(faults[0]["peer"], 0, identifier)
                self.assertEqual(faults[0]["result"], result, identifier)
                # The row keeps its own decision and its own press sequence.
                self.assertEqual(expanded["terminal"], document["terminal"], identifier)
                self.assertEqual(
                    [step["result"] for step in expanded["resolve"]],
                    [step["result"] for step in document["resolve"]], identifier)


class WalkAnswerSettleTest(unittest.TestCase):
    """An accepted walk dismissal must settle before the next walk step.

    Exact-tree full corpus 2026-11-30, H39/H40/H41: the walk posted one
    `/step-forward`, the game queued the local decision, and four milliseconds
    later the walk posted another because the page was still published. The
    game refuses a second press while `http_result` is pending, so the row
    failed before any expectation could be judged. The press already has a
    bounded settle in `settle_terminals`; the walk must use it too.
    """

    def test_walk_answer_presses_every_seat_showing_the_page(self):
        """D28: a shared terminal page needs one press per seat and one settle.

        The game queues a `synchronized_multiplayer` vote and waits for every
        seat's acknowledgement, so pressing only the host leaves both seats on
        the page until the settle deadline. The walk must press each seat that
        actually shows the page and open exactly one bounded `walk-answer`
        pending that closes only after every seat has left it. This must fail
        against a host-only walk answer.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        guest = types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)
        run.peers = [host, guest]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        run.debriefing_pages_seen = {0, 1}
        run.last_fault_at = 0.0
        events = []
        run.events = types.SimpleNamespace(
            event=mock.Mock(side_effect=lambda kind, **fields: events.append((kind, fields))))
        page = {"kind": debriefing_kind("FinalDebriefing")}
        run.latest = {0: state(None, presentation=page),
                      1: state(None, presentation=page)}
        requests = []
        run.answer = mock.Mock(side_effect=lambda peer, path, body, description: (
            requests.append((peer.seat, path, body)) or
            {"direction": "terminal-modal-dismissal", "queued": True}))
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}

        run.walk_act(run.latest[0], step, host)

        # One accepted step-forward per seat that actually shows the page.
        self.assertEqual(run.answer.call_count, 2)
        self.assertEqual({call.args[0].seat for call in run.answer.call_args_list}, {0, 1})
        self.assertEqual({seat for seat, path, _ in requests}, {0, 1})
        self.assertTrue(all(path == "/step-forward" for _, path, _ in requests))
        self.assertTrue(all(body["synchronized_multiplayer"] is True
                            and body["dismissals"] == [{"kind": page["kind"],
                                                        "result": "Completed"}]
                            for _, _, body in requests))
        # Exactly one bounded pending for the shared page, not one per seat.
        self.assertEqual(len(run.terminal_pending), 1)
        pending = run.terminal_pending[0]
        self.assertEqual(pending["action"], "walk-answer")
        self.assertEqual(pending["budget_s"], suite.TERMINAL_SETTLE_BUDGET_S)

        # The single pending stays open while either seat still shows the page.
        run.latest[0] = state(None, presentation=None)
        run.latest[1] = state(None, presentation=page)
        run.poll = mock.Mock()
        run.settle_terminals()
        self.assertEqual(len(run.terminal_pending), 1)
        self.assertEqual(run.terminals, [])

        # It closes only after the second seat leaves too, recording both gone.
        run.latest[1] = state(None, presentation=None)
        run.settle_terminals()
        self.assertEqual(run.terminal_pending, [])
        self.assertEqual(len(run.terminals), 1)
        row = run.terminals[0]
        self.assertEqual(row["action"], "walk-answer")
        self.assertEqual(row["pages"], {"0": "gone", "1": "gone"})
        settled = [fields for kind, fields in events if kind == "terminal_settled"]
        self.assertEqual(len(settled), 1)

    def test_imperative_walk_answer_presses_every_seat_showing_the_page(self):
        """H39/H40: the imperative walk must press every live seat showing the page.

        A shared `FinalDebriefing` requires one `/step-forward` per live seat, even
        when one seat publishes the page with a null rebuild frame (H39) or one
        sample after the host (H40 mission 30). Pressing seat 0 alone leaves both
        seats on the page until the 30 s settle deadline expires. The walk must
        observe every live seat's matching page within the settle bound, hold
        exactly one bounded `walk-answer` pending, and close only after every
        seat has left it.
        """
        page = {"kind": debriefing_kind("FinalDebriefing")}
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}

        for label, initial_guest, guest_rebuild in (
            ("null-frame rebuild (H39)", None, True),
            ("post-host sample (H40)", None, False),
        ):
            with self.subTest(label=label):
                run = suite.ScenarioRun.__new__(suite.ScenarioRun)
                host = types.SimpleNamespace(seat=0, name="host", port=1, alive=lambda: True)
                guest = types.SimpleNamespace(seat=1, name="peer1", port=2, alive=lambda: True)
                run.peers = [host, guest]
                run.expanded = {"walk": "full-campaign", "expect": []}
                run.terminal_pending = []
                run.terminals = []
                run.debriefing_pages_seen = {0}
                run.pages_seen = {0}
                run.terminal_page_seen = True
                run.last_fault_at = 0.0
                events = []
                run.events = types.SimpleNamespace(
                    event=mock.Mock(side_effect=lambda kind, **fields: events.append((kind, fields))))
                run.latest = {
                    0: state(None, presentation=page, frame=9),
                    1: state(None, presentation=initial_guest, frame=1),
                }
                requests = []

                def answer(peer, path, body, description):
                    requests.append((peer.seat, path, body))
                    return {"direction": "terminal-modal-dismissal", "queued": True}

                run.answer = mock.Mock(side_effect=answer)

                guest_sample = (
                    {"frame": None, "presentation": page}
                    if guest_rebuild
                    else state(None, presentation=page, frame=4)
                )

                def poll():
                    if not run.debriefing_pages_seen or 1 not in run.debriefing_pages_seen:
                        run.latest[1] = guest_sample
                        run.debriefing_pages_seen.add(1)
                        run.pages_seen.add(1)

                if guest_rebuild:
                    run.activity, run.last_change = {}, 0.0
                    for name in ("keep_moving", "resolve"):
                        setattr(run, name, mock.Mock())
                    with mock.patch.object(suite, "request", return_value=guest_sample):
                        suite.ScenarioRun.poll(run)
                        run.walk_act(run.latest[0], step, host)
                else:
                    run.poll = mock.Mock(side_effect=poll)
                    run.walk_act(run.latest[0], step, host)

                self.assertEqual(run.answer.call_count, 2)
                self.assertEqual({call.args[0].seat for call in run.answer.call_args_list}, {0, 1})
                self.assertEqual({seat for seat, path, _ in requests}, {0, 1})
                self.assertTrue(all(path == "/step-forward" for _, path, _ in requests))
                self.assertTrue(all(body["synchronized_multiplayer"] is True
                                    and body["dismissals"] == [{"kind": page["kind"],
                                                                "result": "Completed"}]
                                    for _, _, body in requests))
                self.assertEqual(len(run.terminal_pending), 1)
                pending = run.terminal_pending[0]
                self.assertEqual(pending["action"], "walk-answer")
                self.assertEqual(pending["budget_s"], suite.TERMINAL_SETTLE_BUDGET_S)

                run.latest[0] = state(None, presentation=None, frame=10)
                run.settle_terminals()
                self.assertEqual(len(run.terminal_pending), 1)
                self.assertEqual(run.terminals, [])

                run.latest[1] = state(None, presentation=None, frame=5)
                run.settle_terminals()
                self.assertEqual(run.terminal_pending, [])
                self.assertEqual(len(run.terminals), 1)
                row = run.terminals[0]
                self.assertEqual(row["action"], "walk-answer")
                self.assertEqual(row["pages"], {"0": "gone", "1": "gone"})
                settled = [fields for kind, fields in events if kind == "terminal_settled"]
                self.assertEqual(len(settled), 1)

    def test_a_second_debriefing_waits_for_a_late_guest_page(self):
        """H39: a campaign's second debriefing must still press every live seat.

        `debriefing_pages_seen` accumulates every seat that has ever shown a
        debriefing page and is never reset between missions, so by mission 30 it
        holds both seats. The pending-seat wait must not read that as "already
        answered": the guest publishes this mission's page a sample after the
        host, and pressing the host alone leaves both seats on the page until the
        30 s settle deadline expires. This must fail against the stale-set gate.
        """
        page = {"kind": debriefing_kind("FinalDebriefing")}
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", port=1, alive=lambda: True)
        guest = types.SimpleNamespace(seat=1, name="peer1", port=2, alive=lambda: True)
        run.peers = [host, guest]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        # Both seats showed the previous mission's debriefing (global, never reset).
        run.debriefing_pages_seen = {0, 1}
        run.pages_seen = {0, 1}
        run.terminal_page_seen = True
        run.last_fault_at = 0.0
        events = []
        run.events = types.SimpleNamespace(
            event=mock.Mock(side_effect=lambda kind, **fields: events.append((kind, fields))))
        # The host already shows this mission's page; the guest has not yet.
        run.latest = {
            0: state(None, presentation=page, frame=19),
            1: state(None, presentation=None, frame=19),
        }
        requests = []

        def answer(peer, path, body, description):
            requests.append((peer.seat, path, body))
            return {"direction": "terminal-modal-dismissal", "queued": True}

        run.answer = mock.Mock(side_effect=answer)

        # The guest publishes the page on the first poll after the host.
        def poll():
            if run.latest[1].get("presentation") is None:
                run.latest[1] = state(None, presentation=page, frame=19)
                run.debriefing_pages_seen.add(1)

        run.poll = mock.Mock(side_effect=poll)

        run.walk_act(run.latest[0], step, host)

        # One accepted step-forward per live seat, not the host alone.
        self.assertEqual({seat for seat, _, _ in requests}, {0, 1})
        self.assertEqual(run.answer.call_count, 2)
        self.assertTrue(all(path == "/step-forward" for _, path, _ in requests))
        self.assertEqual(len(run.terminal_pending), 1)
        self.assertEqual(run.terminal_pending[0]["action"], "walk-answer")

    def test_a_walk_answer_waits_for_the_bounded_settle_before_the_next_step(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host, types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        run.debriefing_pages_seen = {0, 1}
        run.last_fault_at = 0.0
        run.events = types.SimpleNamespace(event=mock.Mock())
        page = {"kind": debriefing_kind("FinalDebriefing")}
        run.latest = {0: state(None, presentation=page),
                      1: state(None, presentation=page)}
        run.answer = mock.Mock(return_value={
            "direction": "terminal-modal-dismissal", "queued": True})
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}

        run.walk_act(run.latest[0], step, host)
        # Both seats show the shared page, so both are pressed (D28).
        self.assertEqual(run.answer.call_count, 2)
        self.assertEqual({call.args[0].seat for call in run.answer.call_args_list}, {0, 1})
        # The accepted press opens one bounded settle a terminal row uses.
        self.assertEqual(len(run.terminal_pending), 1)
        pending = run.terminal_pending[0]
        self.assertEqual(pending["action"], "walk-answer")
        self.assertEqual(pending["pressed_by"], host.seat)
        self.assertEqual(pending["budget_s"], suite.TERMINAL_SETTLE_BUDGET_S)
        # A second step must not be issued while that decision is pending.
        self.assertFalse(run.walk_decision_ready(run.latest[0], step))

        # Once both seats leave the page, the settle is recorded with its bound.
        run.latest[0] = state(None, presentation=None)
        run.latest[1] = state(None, presentation=None)
        run.poll = mock.Mock()
        run.settle_terminals()
        self.assertEqual(run.terminal_pending, [])
        self.assertEqual(run.terminals[0]["action"], "walk-answer")
        self.assertEqual(run.terminals[0]["pages"], {"0": "gone", "1": "gone"})
        self.assertLessEqual(run.terminals[0]["settle_s"], pending["budget_s"])

    def test_a_host_only_walk_answer_settles_only_after_both_seats_leave(self):
        """The walk-answer settle closes only after every seat left the page.

        The walk now presses every seat that shows the shared page (D28), but
        the bounded settle still requires both seats to leave it: a host-only
        page clear leaves the pending open, and the guest's clear closes it with
        both seats recorded gone. No corpus rerun is claimed.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        guest = types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)
        run.peers = [host, guest]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        run.debriefing_pages_seen = {0, 1}
        run.last_fault_at = 0.0
        events = []
        run.events = types.SimpleNamespace(
            event=mock.Mock(side_effect=lambda kind, **fields: events.append((kind, fields))))
        page = {"kind": debriefing_kind("FinalDebriefing")}
        run.latest = {0: state(None, presentation=page),
                      1: state(None, presentation=page)}
        run.answer = mock.Mock(return_value={
            "direction": "terminal-modal-dismissal", "queued": True})
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}

        # Both seats show the shared page, so both are pressed (D28).
        run.walk_act(run.latest[0], step, host)
        self.assertEqual(run.answer.call_count, 2)
        self.assertEqual({call.args[0].seat for call in run.answer.call_args_list}, {0, 1})
        self.assertEqual(len(run.terminal_pending), 1)

        # Clearing the host's page alone must not close the walk-answer settle.
        run.latest[0] = state(None, presentation=None)
        run.poll = mock.Mock()
        run.settle_terminals()
        self.assertEqual(len(run.terminal_pending), 1)
        self.assertEqual(run.terminals, [])
        self.assertFalse(any(kind == "terminal_settled" for kind, _ in events))

        # Clearing the guest's page closes the same pending with both seats gone.
        run.latest[1] = state(None, presentation=None)
        run.settle_terminals()
        self.assertEqual(run.terminal_pending, [])
        self.assertEqual(len(run.terminals), 1)
        row = run.terminals[0]
        self.assertEqual(row["action"], "walk-answer")
        self.assertEqual(row["pressed_by"], host.seat)
        self.assertEqual(row["pages"], {"0": "gone", "1": "gone"})
        settled = [fields for kind, fields in events if kind == "terminal_settled"]
        self.assertEqual(len(settled), 1)
        self.assertEqual(settled[0]["pages"], row["pages"])

    def test_a_guest_page_appearing_during_the_settle_is_pressed(self):
        """H39 mission 24: the guest page can appear after the first press round.

        Exact-tree evidence `case-H39-e5da5f38fc89.prev-20261214-0255hang`
        (events/samples/host+peer logs, 2026-12-14): the host published the
        FinalDebriefing at frame 4 while the guest stayed at frame 4 with no
        presentation (its sim sat a frame ahead on an intervening PopupText).
        The walk waited the full settle budget for the guest page, pressed the
        host alone, and `settle_terminals` then only observed the host page
        for another budget before the deadline: it never re-posted. When the
        guest page does appear during that settle, the walk must press it
        then (once, for that seat), or the shared page never closes. This
        must fail against the one-shot press: the guest is never pressed and
        the pending stays open past its budget.
        """
        page = {"kind": debriefing_kind("FinalDebriefing")}
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", port=1, alive=lambda: True)
        guest = types.SimpleNamespace(seat=1, name="peer1", port=2, alive=lambda: True)
        run.peers = [host, guest]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        run.debriefing_pages_seen = {0}
        run.pages_seen = {0}
        run.terminal_page_seen = True
        run.last_fault_at = 0.0
        events = []
        run.events = types.SimpleNamespace(
            event=mock.Mock(side_effect=lambda kind, **fields: events.append((kind, fields))))
        run.latest = {
            0: state(None, presentation=page, frame=4),
            1: state(None, presentation=None, frame=4),
        }
        requests = []

        def answer(peer, path, body, description):
            requests.append((peer.seat, path, body))
            return {"direction": "terminal-modal-dismissal", "queued": True}

        run.answer = mock.Mock(side_effect=answer)
        # The guest never publishes during the walk's first wait; armed after
        # the answer, it publishes on the first settle poll, as the
        # intervening popup resolves.
        armed = [False]
        appeared = []

        def poll():
            if armed[0] and not appeared:
                appeared.append(True)
                run.latest[1] = state(None, presentation=page, frame=5)
                run.debriefing_pages_seen.add(1)
                run.pages_seen.add(1)

        run.poll = mock.Mock(side_effect=poll)

        with mock.patch.object(suite, "TERMINAL_SETTLE_BUDGET_S", 0.3), \
                mock.patch.object(suite.time, "sleep"):
            run.walk_act(run.latest[0], step, host)
            # The settle drives the re-post: opening the pending is not the end
            # of the answer, it is the start of the bounded wait for both pages.
            armed[0] = True
            run.poll()
            run.settle_terminals()
            # One press per seat in total: the host at the answer, the guest
            # when its page appeared during the settle.
            self.assertEqual({seat for seat, _, _ in requests}, {0, 1})
            self.assertEqual(run.answer.call_count, 2)
            self.assertEqual(len(run.terminal_pending), 1)

        # Both pages clear: the same pending closes with both recorded gone.
        run.latest[0] = state(None, presentation=None, frame=5)
        run.latest[1] = state(None, presentation=None, frame=5)
        run.settle_terminals()
        self.assertEqual(run.terminal_pending, [])
        self.assertEqual(len(run.terminals), 1)
        self.assertEqual(run.terminals[0]["pages"], {"0": "gone", "1": "gone"})

    def test_a_posted_seat_is_never_repressed_while_its_page_persists(self):
        """D25 bound: a seat whose press was accepted is pressed once.

        The engine refuses a second dismissal while `http_result` retains the
        first (`terminal modal already retains a local decision pending
        publication or authority`), so the settle's re-post must target only
        seats that have not been pressed for this answer, never re-press a
        seat still showing the page after its accepted press.
        """
        page = {"kind": debriefing_kind("FinalDebriefing")}
        step = {"action": "answer_page", "result": "Completed", "kind": page["kind"]}
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", port=1, alive=lambda: True)
        guest = types.SimpleNamespace(seat=1, name="peer1", port=2, alive=lambda: True)
        run.peers = [host, guest]
        run.expanded = {"walk": "full-campaign", "expect": []}
        run.terminal_pending = []
        run.terminals = []
        run.debriefing_pages_seen = {0, 1}
        run.pages_seen = {0, 1}
        run.terminal_page_seen = True
        run.last_fault_at = 0.0
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.latest = {
            0: state(None, presentation=page, frame=5),
            1: state(None, presentation=page, frame=5),
        }
        run.answer = mock.Mock(return_value={
            "direction": "terminal-modal-dismissal", "queued": True})
        run.poll = mock.Mock()

        run.walk_act(run.latest[0], step, host)
        self.assertEqual(run.answer.call_count, 2)

        # Both pages persist through several settle polls: no seat is pressed
        # a second time, and the pending stays open inside its budget.
        run.settle_terminals()
        run.settle_terminals()
        self.assertEqual(run.answer.call_count, 2)
        self.assertEqual(len(run.terminal_pending), 1)


class FrozenSkewLeaveTest(unittest.TestCase):
    """H39 mission 28: frozen skewed cursors must not deadlock the leave.

    Exact-tree evidence `case-H39-e5da5f38fc89` (2026-12-14): the win prompt
    froze the seats at host frame 2 / peer frame 3 behind an unacknowledged
    PopupText; the frames never moved again, so zero skew was unreachable by
    construction and the leave confirmation died on its deadline without
    ever posting. A skew whose frames are moving still waits for alignment
    (D24 late input); a skew whose frames have stopped moving is a stall
    the post itself must resolve, so the wait posts once the frames are
    measured frozen instead of concluding at the deadline.
    """

    def driver(self, host_frame=0, peer_frame=0):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": host_frame}, 1: {"frame": peer_frame}}
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host, types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.events = types.SimpleNamespace(event=mock.Mock())
        posts = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             posts.append((name, path, body)) or {"ok": True})
        run.poll = mock.Mock()
        return run, host, posts

    def test_a_frozen_skew_posts_the_leave_instead_of_deadlocking(self):
        # Mission-28 shape: start frame 0, host frozen at 2, peer frozen at 3.
        run, host, posts = self.driver(host_frame=0, peer_frame=0)

        def poll():
            run.latest[0]["frame"] = 2
            run.latest[1]["frame"] = 3

        run.poll = mock.Mock(side_effect=poll)
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite, "BARRIER_DEADLINE_S", 5), \
                mock.patch.object(suite, "SURFACE_RETRY_S", 0):
            run.confirm_win_leave(host, "walk_result_leave")
        self.assertEqual(posts, [("walk_result_leave", "/command", "QuitMissionRequested")])

    def test_a_moving_skew_still_waits_for_alignment(self):
        # D24 shape: frames keep moving and the skew closes over samples; the
        # leave must still post only at zero skew, never at a moving skew.
        run, host, posts = self.driver(host_frame=100, peer_frame=103)

        def poll():
            run.latest[0]["frame"] += 2
            run.latest[1]["frame"] += 1

        run.poll = mock.Mock(side_effect=poll)
        aligned_at_post = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             aligned_at_post.append(run.cursors_aligned()) or {"ok": True})
        with mock.patch.object(suite.time, "sleep"):
            run.confirm_win_leave(host, "script_win_leave")
        self.assertEqual(aligned_at_post, [True])


class WonMissionResultConfirmationTest(unittest.TestCase):
    """A won result raises LeaveMissionNow; the player must confirm it."""

    def driver(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": 100}, 1: {"frame": 100}}
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host, types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.events = types.SimpleNamespace(event=mock.Mock())
        posts = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             posts.append((name, path, body)) or {"ok": True})

        def poll():
            for sample in run.latest.values():
                sample["frame"] += 1

        run.poll = mock.Mock(side_effect=poll)
        return run, host, posts

    def test_a_won_fault_confirms_the_leave_prompt(self):
        run, host, posts = self.driver()
        with mock.patch.object(suite.time, "sleep"):
            run.end_mission(host, {"result": "won"})
        self.assertEqual(posts[0], ("mission_result", "/mission-result", {"result": "won"}))
        self.assertEqual(posts[1], ("mission_result_leave", "/command", "QuitMissionRequested"))
        self.assertGreaterEqual(run.latest[0]["frame"], 102)

    def test_a_won_walk_step_confirms_the_leave_prompt(self):
        run, host, posts = self.driver()
        with mock.patch.object(suite.time, "sleep"):
            run.walk_act(state(), {"action": "end_mission", "result": "won"}, host)
        self.assertEqual(posts[0], ("mission_result", "/mission-result", {"result": "won"}))
        self.assertEqual(posts[1], ("walk_result_leave", "/command", "QuitMissionRequested"))

    def test_a_non_winning_result_does_not_confirm_a_leave_prompt(self):
        run, host, posts = self.driver()
        run.end_mission(host, {"result": "aborted"})
        self.assertEqual(posts, [("mission_result", "/mission-result", {"result": "aborted"})])


class ScriptWinSkewTest(unittest.TestCase):
    """H38 must mark the win at one frame on both seats."""

    def test_a_skewed_pair_does_not_fire_the_script_win_fault(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": 100}, 1: {"frame": 103}}
        run.peers = [types.SimpleNamespace(seat=0, alive=lambda: True),
                     types.SimpleNamespace(seat=1, alive=lambda: True)]
        fault = {"at": {"frame": 40}, "peer": 0, "fault": "script-win"}
        run.faults = [dict(fault)]
        run.due = mock.Mock(return_value=True)
        run.apply = mock.Mock()
        run.dispatch_faults()
        self.assertEqual(run.faults, [fault])
        run.apply.assert_not_called()

        run.latest[1]["frame"] = 100
        run.dispatch_faults()
        self.assertEqual(run.faults, [])
        run.apply.assert_called_once_with(fault)

    def test_a_skewed_pair_does_not_fire_the_mission_result_fault(self):
        """H23: `/mission-result` posts a host-authored `ForceMissionEnd` that
        every seat applies at its own frame. A predicting client that is frames
        ahead reads the echo as a late input; its rollback reconstructs the
        target frame from an incomplete journal (the host's mission-end command
        has not been recorded into the client's buffer yet), so the client
        applies the terminal flow at a different frame and the frame-50 hash
        comparison desyncs (D12 / #83, D24 / #128 family). The mission-result
        fault needs the same zero-skew precondition `command` / `script-win`
        already hold.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": 100}, 1: {"frame": 103}}
        run.peers = [types.SimpleNamespace(seat=0, alive=lambda: True),
                     types.SimpleNamespace(seat=1, alive=lambda: True)]
        fault = {"at": {"frame": 40}, "peer": 0, "fault": "mission-result",
                 "result": "aborted"}
        run.faults = [dict(fault)]
        run.due = mock.Mock(return_value=True)
        run.apply = mock.Mock()
        run.dispatch_faults()
        self.assertEqual(run.faults, [fault])
        run.apply.assert_not_called()

        run.latest[1]["frame"] = 100
        run.dispatch_faults()
        self.assertEqual(run.faults, [])
        run.apply.assert_called_once_with(fault)


class ScriptWinReplicatedTest(unittest.TestCase):
    """H38: the scripted win is one replicated command, not per-seat natives.

    A per-seat `HarnessMarkMissionWon` native froze the seats on the frames they
    each processed it (a one-frame skew), so `confirm_win_leave` could never see
    zero skew and H38 hung. The replicated `HarnessScriptedWin` command latches
    the win at one authoritative frame on both seats, exactly as
    `ForceMissionEnd { Won }` does, so the leave confirmation posts cleanly.
    """

    def driver(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": 100}, 1: {"frame": 100}}
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host, types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.events = types.SimpleNamespace(event=mock.Mock())
        posts = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             posts.append((peer.seat, name, path, body)) or {"ok": True})

        def poll():
            for sample in run.latest.values():
                sample["frame"] += 1

        run.poll = mock.Mock(side_effect=poll)
        return run, host, posts

    def test_script_win_posts_one_replicated_command_to_the_host(self):
        run, host, posts = self.driver()
        with mock.patch.object(suite.time, "sleep"):
            run.script_win(host)
        # Exactly one win command, host-issued and replicated, never a per-seat
        # native. Then the leave confirmation, at zero skew.
        self.assertEqual(posts[0], (0, "script_win", "/command", "HarnessScriptedWin"))
        self.assertEqual(posts[1],
                         (0, "script_win_leave", "/command", "QuitMissionRequested"))
        self.assertEqual(len(posts), 2)
        self.assertFalse(any(path == "/native" for _, _, path, _ in posts),
                         "the scripted win must not be a per-seat native call")


class SessionCutConnectTest(unittest.TestCase):
    """The relaunched host has a new connect string; peer1 must use it."""

    def test_the_session_cut_rejoins_with_the_host_s_fresh_connect_string(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host_state = state(campaign_facts(current_mission=1), frame=100)
        guest_state = state(None, frame=100)
        run.latest = {0: host_state, 1: guest_state}
        run.trace = [({"seat": 0, "role": "host"}, host_state),
                     ({"seat": 1, "role": "client"}, guest_state)]
        run.save_baseline = {1: []}
        run.expanded = {"walk": "two-session", "terminal": None}
        run.sessions = []
        run.connect = {"address": "stale-lobby"}
        run.events = types.SimpleNamespace(event=mock.Mock())
        peers = []
        for seat, name, role in ((0, "host", "host"), (1, "peer1", "client")):
            peers.append(types.SimpleNamespace(
                seat=seat, name=name, role=role, install=Path(f"/installs/{name}"),
                launches=1, signal=mock.Mock(), launch=mock.Mock(),
                process=types.SimpleNamespace(wait=mock.Mock()),
                exit_status=lambda: -9))
        run.peers = peers
        run.await_session_resume = mock.Mock()
        run.connect_string = mock.Mock()
        fresh = {"address": "fresh-lobby"}

        def wait(description, predicate, seconds=None):
            self.assertIn("connect", description)
            peers[0].launch.assert_called_once()
            peers[1].launch.assert_not_called()
            return fresh

        run.wait = mock.Mock(side_effect=wait)

        run.session_cut({"at": {"mission_index": 1}, "peer": 0,
                         "fault": "session-cut"})

        self.assertEqual(run.connect, fresh)
        run.wait.assert_called_once()
        self.assertIs(run.wait.call_args.args[1], run.connect_string)
        for peer in peers:
            peer.launch.assert_called_once()
        run.await_session_resume.assert_called_once_with(run.sessions[0])


class PollFrameGuardTest(unittest.TestCase):
    """A null-frame sample is not a live observation of a peer."""

    def test_a_state_without_a_frame_does_not_replace_the_last_live_sample(self):
        live = state(campaign_facts(current_mission=21), frame=45)
        with tempfile.TemporaryDirectory() as directory:
            run = suite.ScenarioRun.__new__(suite.ScenarioRun)
            run.run = Path(directory)
            run.trace, run.latest = [], {0: live}
            run.activity, run.last_change = {}, 0
            run.last_frame = None
            run.last_presented = 0
            run.dismissals, run.post_terminal_dismissals = 0, 0
            run.terminal_page_seen, run.pages_seen = False, set()
            run.debriefing_pages_seen = set()
            run.faults, run.resolves = [], []
            run.terminal_pending = []
            run.events = types.SimpleNamespace(event=mock.Mock(), started=0)
            peer = types.SimpleNamespace(
                seat=0, name="host", role="host", port=1, alive=lambda: True,
                samples=Path(directory) / "samples.jsonl")
            run.peers = [peer]
            for name in ("keep_moving", "resolve", "settle_terminals"):
                setattr(run, name, mock.Mock())

            with mock.patch.object(suite, "request", return_value={
                    "frame": None, "campaign": None}):
                run.poll()
            self.assertEqual(run.latest[0], live)
            self.assertEqual(run.trace, [])
            self.assertFalse(peer.samples.exists())


class DeclarativeCampaignChoiceTest(unittest.TestCase):
    """H36's post-resolve step commits the game's suggested next mission.

    The declarative row owns the win and the debriefing presses. After those
    resolve, the host waits at Sherwood for the game's own suggestion and
    commits exactly that index through the same helper the imperative walk
    uses. No mission order is computed here and the mission is never ended a
    second time.
    """

    def corpus(self, identifier="H36"):
        contract = scenario_corpus.load_contract()
        defaults, scenarios = scenario_corpus.load_corpus()
        expanded = scenario_corpus.expanded(identifier, scenarios, defaults, contract)
        return contract, defaults, scenarios, expanded

    def test_H36_declares_a_post_resolve_host_choice_step(self):
        contract, defaults, scenarios, expanded = self.corpus()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        document = scenarios["H36"][1]
        self.assertEqual(document["campaign-choice"], {"peer": 0})
        self.assertTrue(document["campaign"])
        self.assertEqual([step["result"] for step in document["resolve"]],
                         ["Completed", "Completed"])
        self.assertEqual(expanded["campaign-choice"], {"peer": 0})
        # The rows that inherit H36's handoff inherit its step; the imperative
        # walk owns its own decisions and must not get a second commitment.
        for identifier in ("H38", "H44"):
            _, _, _, child = self.corpus(identifier)
            self.assertEqual(child["campaign-choice"], {"peer": 0}, identifier)
        _, _, _, walk = self.corpus("H39")
        self.assertNotIn("campaign-choice", walk)

    def test_a_choice_step_is_valid_only_after_a_campaign_resolve(self):
        contract, defaults, scenarios, _ = self.corpus()
        base = scenarios["H36"][1]
        mutations = (
            ("peer", {"campaign-choice": {"peer": 1}}),
            ("extra field", {"campaign-choice": {"peer": 0, "mission_idx": 2}}),
            ("missing resolve", {"resolve": []}),
            ("non-campaign", {"campaign": False}),
            ("imperative walk", {"walk": "full-campaign"}),
        )
        for label, change in mutations:
            with self.subTest(label=label):
                document = copy.deepcopy(base)
                document.update(change)
                broken = dict(scenarios)
                broken["H36"] = (broken["H36"][0], document)
                errors = scenario_corpus.validate(defaults, broken, contract)
                self.assertTrue(errors, label)
                self.assertTrue(any("campaign-choice" in error for error in errors), errors)

    def driver(self, sample):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: sample, 1: state(None, frame=sample["frame"])}
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host, types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.expanded = {"campaign-choice": {"peer": 0}}
        run.resolves, run.terminal_pending, run.faults = [], [], []
        run.walk_last_idx, run.choices, run.trace = None, [], []
        run.handoff_indices = set()
        run.events_cursor = 0
        run.note_entered_missions = mock.Mock()
        run.dispatch_faults = mock.Mock()
        posts = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             posts.append((name, path, body)) or {"ok": True})
        def answer(peer, path, body, description):
            if path == "/state":
                # D29's bounded deployment readback sees the host's fresh HQ
                # facts with the game's suggestion committed.
                latest = run.latest.get(0) or sample
                facts = dict(latest.get("campaign") or {})
                facts["next_mission_idx"] = facts.get("suggested_choice")
                return dict(latest, campaign=facts)
            return {
                "next_seq": 1,
                "events": [{"kind": "campaign_choice", "seat": 0,
                            "detail": {"mission_idx": 5}}],
            }

        run.answer = mock.Mock(side_effect=answer)
        run.poll = mock.Mock()
        return run, host, posts

    def test_the_step_commits_the_suggestion_after_the_resolve(self):
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=5, accessible_mission_indices=[2, 5])
        run, host, posts = self.driver(state(facts))
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.ScenarioRun, "start_mission_from_hq") as hq_exit:
            run.commit_declarative_choice()
        hq_exit.assert_called_once_with(host, 5)
        self.assertEqual(posts, [
            ("command", "/command", {"CampaignSelectNextMission": {"mission_idx": 5}}),
            ("walk_blazon_off", "/command",
             {"SetMenToBlazonConversionMode": {"on": False}}),
            ("walk_deploy", "/command",
             {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}}),
        ])
        self.assertEqual(run.choices[0]["suggested_choice"], 5)
        self.assertEqual(run.choices[0]["mission_idx"], 5)

    def test_the_imperative_walk_records_a_direct_handoff_without_a_command(self):
        """H39/H40's walk must make a no-map handoff observable to campaign-choice."""
        facts = campaign_facts(current_mission=30, awaiting_choice=False,
                               suggested_choice=None, sherwood_mission_idx=21)
        sample = state(facts, map="nottingham", frame=200)
        run, host, posts = self.driver(sample)
        run.expanded = {"walk": "full-campaign"}
        run.walk_last_idx = 21
        run.trace = [({"seat": 0, "role": "host"}, sample)]
        step = suite.campaign_walk_step(sample, "won")
        self.assertEqual(step["action"], "end_mission")
        self.assertTrue(run.direct_handoff_at(sample, step, facts))
        run.handoff_indices.add(30)
        run.record_campaign_handoff(sample, host, 21, 30, "walk")
        self.assertEqual(posts, [])
        self.assertEqual(run.choices[0]["kind"], "handoff")
        self.assertEqual(run.choices[0]["mission_idx"], 30)
        self.assertEqual(run.choices[0]["from_mission"], 21)
        self.assertFalse(run.direct_handoff_at(sample, step, facts))
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("walk_campaign_handoff", names)
        record = {"campaign_choices": run.choices, "trace": [], "latest": {},
                  "texts": {}, "peers": [{"seat": 0, "role": "host"}]}
        ok, detail, _ = suite.evaluate_expectation(
            {"assert": "campaign-choice", "peers": [0]},
            dict(record, campaign_choices=[dict(run.choices[0], entered_idx=30)]))
        self.assertTrue(ok, detail)

    def test_a_handoff_entry_binds_the_mission_already_visible_in_the_trace(self):
        facts = campaign_facts(current_mission=30, sherwood_mission_idx=21)
        sample = state(facts, map="nottingham", frame=200)
        run, host, _ = self.driver(sample)
        run.trace = [({"seat": 0, "role": "host"}, sample)]
        choice = run.record_campaign_handoff(sample, host, 21, 30, "walk")
        suite.ScenarioRun.note_entered_missions(run)
        self.assertEqual(choice["entered_idx"], 30)

    def test_a_game_handoff_without_a_choice_satisfies_the_step(self):
        """A campaign with one accessible mission may not open a choice map."""
        run, host, posts = self.driver(state(campaign_facts(current_mission=21),
                                             map="lincoln"))

        def poll():
            if run.latest[0]["map"] == "lincoln":
                run.latest[0] = state(campaign_facts(current_mission=30),
                                      map="nottingham", frame=200)

        run.poll = mock.Mock(side_effect=poll)
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.time, "monotonic",
                                  side_effect=itertools.count(0, 10)):
            run.commit_declarative_choice()
        self.assertEqual(posts, [])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("declarative_campaign_handoff", names)

    def test_the_step_waits_for_the_suggestion_and_for_the_pages_to_close(self):
        facts = campaign_facts(current_mission=21)
        run, host, posts = self.driver(state(facts))
        run.resolves = [{"peer": 1, "result": "Completed"}]
        run.terminal_pending = [{"action": "next"}]

        def poll():
            if run.resolves:
                run.resolves.pop()
                run.terminal_pending.clear()
                return
            run.latest[0] = state(campaign_facts(
                current_mission=0, awaiting_choice=True, suggested_choice=5,
                accessible_mission_indices=[2, 5]))

        run.poll = mock.Mock(side_effect=poll)
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.ScenarioRun, "start_mission_from_hq"):
            run.commit_declarative_choice()
        self.assertEqual(posts, [
            ("command", "/command", {"CampaignSelectNextMission": {"mission_idx": 5}}),
            ("walk_blazon_off", "/command",
             {"SetMenToBlazonConversionMode": {"on": False}}),
            ("walk_deploy", "/command",
             {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}}),
        ])
        self.assertGreaterEqual(run.poll.call_count, 2)


class ReplicatedInputSkewTest(unittest.TestCase):
    """#128 / D24: a replicated command posted while the seats' frame cursors
    are apart is a late input on the predicting seat. Its rollback chain is
    what invalidated H38's frame-50 hash comparison and desynced the campaign
    walk after the mission-1 to mission-2 handoff (frame 175). Every driver
    surface that posts a replicated command must wait for zero skew first,
    exactly as `dispatch_faults` already does for `command` / `script-win`.
    """

    def driver(self, host_frame=100, peer_frame=103, advance=(2, 1)):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {0: {"frame": host_frame}, 1: {"frame": peer_frame}}
        run.peers = [types.SimpleNamespace(seat=0, name="host", alive=lambda: True),
                     types.SimpleNamespace(seat=1, name="peer1", alive=lambda: True)]
        run.events = types.SimpleNamespace(event=mock.Mock())
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body, run.cursors_aligned()))
            return {"ok": True}

        run.post = mock.Mock(side_effect=post)

        def poll():
            # The host catches up one frame per poll: the skew closes over
            # several samples, as it does when a stalled host resumes.
            run.latest[0]["frame"] += advance[0]
            run.latest[1]["frame"] += advance[1]

        run.poll = mock.Mock(side_effect=poll)
        return run, run.peers[0], posts

    def test_a_leave_confirmation_waits_until_both_cursors_are_aligned(self):
        run, host, posts = self.driver()
        with mock.patch.object(suite.time, "sleep"):
            run.confirm_win_leave(host, "script_win_leave")
        self.assertEqual(len(posts), 1)
        self.assertTrue(posts[0][3],
                        "the replicated leave was posted while the client was ahead")
        self.assertEqual(posts[0][:3],
                         ("script_win_leave", "/command", "QuitMissionRequested"))

    def test_a_walk_mission_result_waits_until_both_cursors_are_aligned(self):
        run, host, posts = self.driver()
        with mock.patch.object(suite.time, "sleep"):
            run.walk_act(state(), {"action": "end_mission", "result": "aborted"}, host)
        self.assertEqual(len(posts), 1)
        self.assertTrue(posts[0][3],
                        "the walk result was posted while the client was ahead")
        self.assertEqual(posts[0][:3],
                         ("mission_result", "/mission-result", {"result": "aborted"}))

    def test_a_predicting_peer_still_blocks_a_host_authored_commit_choice(self):
        # The dangerous direction must keep waiting: a peer ahead of the host
        # predicts frames the host command has not reached, so the echo is a
        # late input (#128/D24). The lag admission must not admit it.
        run, host, posts = self.driver(host_frame=800, peer_frame=805,
                                       advance=(1, 1))
        with mock.patch.object(suite.time, "sleep"):
            with mock.patch.object(suite, "BARRIER_DEADLINE_S", 0.3):
                with self.assertRaises(suite.ScenarioDeadline):
                    run.wait_for_cursors("commit campaign choice 36",
                                         allow_peer_lag=True)

    def test_a_lagging_peer_does_not_block_a_host_authored_commit_choice(self):
        # H39 proof-f89 (853s hang): after a Pseudo resolution the Sherwood
        # clock runs long with no mission-entry reset; the peer ticks ~4%
        # slower and lags 16->38 frames while hashes agree at every compared
        # frame (desync_count=0). Exact-equality `wait_for_cursors` then
        # never returns and the walk burns its 90s deadline without posting.
        # The dangerous direction is a PREDICTING peer ahead of the host
        # (late-input rollback, #128/D24); a lagging peer behind the host
        # clock is not that shape and must not block the HQ commit.
        run, host, posts = self.driver(host_frame=805, peer_frame=789,
                                       advance=(1, 1))
        captured = {}

        def commit():
            run.wait_for_cursors("commit campaign choice 36",
                                   allow_peer_lag=True)
            captured["posts"] = list(posts)

        with mock.patch.object(suite.time, "sleep"):
            commit()
        self.assertEqual(run.poll.call_count, 0,
                         "a lagging peer must not spin the cursor wait")
        self.assertEqual(captured["posts"], [],
                         "the wait returns before any post is made")

    def test_an_aligned_pair_posts_after_the_win_frame_only(self):
        run, host, posts = self.driver(100, 100, advance=(2, 2))
        with mock.patch.object(suite.time, "sleep"):
            run.confirm_win_leave(host, "script_win_leave")
        # One poll advances the frame past the win prompt; no extra wait for
        # cursor alignment is needed when the pair was already together.
        self.assertEqual(run.poll.call_count, 1)
        self.assertEqual(posts[-1][:3],
                         ("script_win_leave", "/command", "QuitMissionRequested"))


class DeadSeatWaitTest(unittest.TestCase):
    """A wait for another seat's cursor must name a seat that is gone.

    A supervised display that expired under a long row took both games with
    it, and the leave wait then spent its whole barrier deadline: `cursors_aligned`
    only ever sees live peers, so a dead seat can never satisfy it.
    """

    def driver(self, host_alive=True, guest_alive=True):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.latest = {
            0: {"frame": 0, "multiplayer": {"admission": "waiting_for_start"}},
            1: {"frame": 0, "multiplayer": {"admission": "running"}},
        }
        run.peers = [
            types.SimpleNamespace(seat=0, name="host", alive=lambda: host_alive,
                                  exit_status=lambda: 1),
            types.SimpleNamespace(seat=1, name="peer1", alive=lambda: guest_alive,
                                  exit_status=lambda: 1),
        ]
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.post = mock.Mock()
        run.poll = mock.Mock()
        return run

    def assert_names_dead_seat(self, run, wait, seat):
        with mock.patch.object(suite.time, "sleep"):
            with self.assertRaises(suite.ScenarioDeadline) as caught:
                wait()
        message = str(caught.exception)
        self.assertIn(seat, message)
        self.assertIn("exited with status 1", message)
        self.assertEqual(run.poll.call_count, 0,
                         "a dead seat is named before another sample is read")

    def test_a_leave_confirmation_names_a_dead_guest(self):
        run = self.driver(guest_alive=False)
        self.assert_names_dead_seat(
            run, lambda: run.confirm_win_leave(run.peers[0], "walk_result_leave"), "peer1")
        run.post.assert_not_called()

    def test_a_leave_confirmation_names_a_dead_host(self):
        run = self.driver(host_alive=False)
        self.assert_names_dead_seat(
            run, lambda: run.confirm_win_leave(run.peers[0], "walk_result_leave"), "host")
        run.post.assert_not_called()

    def test_a_cursor_wait_names_a_dead_seat(self):
        run = self.driver(guest_alive=False)
        self.assert_names_dead_seat(
            run, lambda: run.wait_for_cursors("commit campaign choice 10"), "peer1")


class SupervisionBudgetTest(unittest.TestCase):
    """A supervised child's TTL is a backstop, never the row's own end."""

    def test_every_supervised_child_outlives_the_row(self):
        for budget in (600, 1800, 3600):
            expanded = {"budget_s": budget}
            self.assertEqual(suite.row_budget_s(expanded), budget)
            self.assertEqual(suite.supervised_budget_s(expanded),
                             budget + suite.SUPERVISION_MARGIN_S)
            self.assertGreater(suite.supervised_budget_s(expanded), budget)

    def test_the_default_row_budget_applies_when_the_row_names_none(self):
        self.assertEqual(suite.row_budget_s({}), suite.DEFAULT_BUDGET_S)


class SherwoodChoiceDeploymentTest(unittest.TestCase):
    """D29: committing a Sherwood choice must deploy the chosen mission."""

    def test_commit_choice_posts_the_ui_deployment_sequence(self):
        """The driver must replay every command the Sherwood UI sends.

        Selecting the mission alone leaves the host on the HQ with an
        accepted-but-unentered choice (`awaiting_choice: true`,
        `next_mission_idx: null`). The UI path
        `dispatch_sherwood_mission_choice` follows `CampaignSelectNextMission`
        with `SetMenToBlazonConversionMode { on: false }` and
        `DispatchStartupMessage { msg: 1000, arg1: 0, arg2: 0 }`; that startup
        message is the game-driven walk across the log that enters the mission.
        The driver must post the same three commands in the same order, after a
        single cursor alignment, and must not mark the choice entered until
        `/state` publishes the field mission.
        """
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=20, accessible_mission_indices=[20])
        sample = state(facts, map="sherwood")
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", display=":99", alive=lambda: True)
        run.peers = [host]
        run.run = Path("/tmp/evidence")
        run.trace = []
        run.choices = []
        run.latest = {0: {"frame": 101}}
        run.events_cursor = 0
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.poll = mock.Mock()
        run.wait_for_cursors = mock.Mock()
        posts = []
        run.post = mock.Mock(side_effect=lambda peer, name, path, body, description:
                             posts.append((name, path, body)) or {"ok": True})
        admitted = campaign_facts(current_mission=0, awaiting_choice=True,
                                  suggested_choice=20, accessible_mission_indices=[20],
                                  next_mission_idx=20)
        entered = campaign_facts(current_mission=20, awaiting_choice=False,
                                 suggested_choice=None)
        state_reads = []

        def answer(peer, path, body, description):
            if path == "/host-debug":
                return {"sherwood_hud": {
                    "start_mission": {"x": 0, "y": 0, "w": 10, "h": 10},
                    "start_mission_enabled": True,
                    "confirmation": "start_mission"}}
            if path == "/state":
                # The game's fresh HQ facts after the posts: the choice is
                # admitted as `next_mission_idx` while still on Sherwood. No
                # engine-dump or log text is consulted. After the HUD exit the
                # chosen mission is the running one.
                state_reads.append(1)
                if len(state_reads) == 1:
                    return state(admitted, map="sherwood", frame=101)
                return state(entered, map="nottingham", frame=140)
            return {
                "next_seq": 1,
                "events": [{"kind": "campaign_choice", "seat": 0,
                            "detail": {"mission_idx": 20}}],
            }

        run.answer = mock.Mock(side_effect=answer)
        step = suite.campaign_walk_step(sample, "won")
        self.assertEqual(step["action"], "choose_next")
        self.assertEqual(step["mission_idx"], 20)

        clicks, keys = [], []
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  clicks.append((x, y))), \
                mock.patch.object(suite.input_worker, "client_key",
                                  lambda display, name, evidence: keys.append(name)):
            run.commit_choice(sample, step, host)

        # The HQ exit is the real HUD control at the centre of the published
        # rect, and its Yes/No confirmation is answered with the Yes shortcut.
        self.assertEqual(clicks, [(5, 5)])
        self.assertEqual(keys, ["Return"])
        self.assertEqual(posts, [
            ("command", "/command",
             {"CampaignSelectNextMission": {"mission_idx": 20}}),
            ("walk_blazon_off", "/command",
             {"SetMenToBlazonConversionMode": {"on": False}}),
            ("walk_deploy", "/command",
             {"DispatchStartupMessage": {"msg": 1000, "arg1": 0, "arg2": 0}}),
        ])
        # All three replicated inputs share the one pre-choice cursor wait.
        run.wait_for_cursors.assert_called_once()
        # A bounded `/state` readback pins that the deployment sequence was
        # admitted at the HQ (mission 20 committed, still on Sherwood) before
        # the choice event was read. It records admission, not frame grouping
        # and not mission entry.
        paths = [call.args[1] for call in run.answer.call_args_list]
        self.assertIn("/state", paths)
        self.assertTrue(any(path.startswith("/events") for path in paths))
        admitted = [call.kwargs for call in run.events.event.call_args_list
                    if call.args[0] == "campaign_deployment_admitted"]
        self.assertEqual(len(admitted), 1)
        self.assertEqual(admitted[0]["mission_idx"], 20)
        self.assertEqual(admitted[0]["frame"], 101)
        self.assertEqual(admitted[0]["next_mission_idx"], 20)
        self.assertTrue(admitted[0]["at_hq"])
        # An accepted choice is not the entry: commit leaves `entered_idx`
        # unset and the HQ screen still waiting. Only a `/state` sample that
        # publishes the field mission may bind the entry.
        self.assertEqual(len(run.choices), 1)
        self.assertIsNone(run.choices[0]["entered_idx"])
        self.assertIsNone(run.choices[0]["screen"]["next_mission_idx"])
        self.assertTrue(run.choices[0]["screen"]["awaiting_choice"])
        run.trace.append(({"seat": 0, "role": "host"},
                          state(campaign_facts(current_mission=20,
                                               next_mission_idx=None),
                                map="nottingham", frame=200)))
        suite.ScenarioRun.note_entered_missions(run)
        self.assertEqual(run.choices[0]["entered_idx"], 20)

    def test_deployment_walk_eaten_by_gather_is_reposted_in_readiness_wait(self):
        # H39 @ 89be095bf (mission 23): the compose burst selected Robin
        # (character:0) + 3 fillers and one msg-1000 walk admitted only
        # 3 of beam 4 — Robin's run was interrupted before zone entry
        # (the speech-gather race the engine test documents). The
        # readiness wait then polled `/host-debug` for 90s without ever
        # re-posting GoToExit, although a player re-presses it. Bounded
        # re-post while the gate stays closed and the team is short.
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", display=":99")
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.run = Path("/tmp/evidence")
        run.post = mock.Mock(return_value={"ok": True})
        rect = {"x": 979, "y": 105, "w": 41, "h": 41}
        walks = {"n": 0}
        clicks = []

        def answer(peer, path, body, description):
            if path == "/state":
                # After the confirmed click the entry readback must see
                # the mission itself; before that the HQ selection screen.
                entered = walks["n"] >= 2 and clicks
                return {"frame": 1200, "map": "sherwood" if not entered else "Derby",
                        "multiplayer": {"admission": "running"},
                        "campaign": {"current_mission": 23 if not entered else 23,
                                     "next_mission_idx": None if entered else 23}}
            # First walk: team short (3 of 4, Robin missing), gate closed.
            # After the re-post: team full, requirements met, gate open,
            # and the click opens the Yes/No confirmation.
            full = walks["n"] >= 2
            return {"sherwood_hud": {
                "start_mission": rect,
                "start_mission_enabled": full,
                "start_mission_offered": full,
                "input_blocker": None,
                "confirmation": "start_mission" if clicks else None,
                # (rect published on every read, like the real surface)
                "deployment": {
                    "beam_mes": 4,
                    "mission_team_indices": [5, 4, 7, 0] if full else [5, 4, 7],
                    "team_requirements_met": full,
                    "required_characters": [0],
                }}}

        def post(peer, name, path, body, description):
            if name == "walk_deploy":
                walks["n"] += 1
            return {"ok": True}

        run.post = mock.Mock(side_effect=post)
        run.answer = mock.Mock(side_effect=answer)
        run.hq_surface = mock.Mock(
            side_effect=lambda peer, description: answer(
                peer, "/host-debug", None, description)["sherwood_hud"])
        run.dismiss_held_surface = mock.Mock(return_value=((None, 0.0), 0))
        run.wait_for_cursors = mock.Mock()
        clicks = []
        keys = []
        # The first walk is the commit_choice post (before readiness);
        # seed it so the re-post inside the wait is the second.
        walks["n"] = 1
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 2), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  clicks.append((x, y))), \
                mock.patch.object(suite.input_worker, "client_key",
                                  lambda display, name, evidence:
                                  keys.append(name)):
            run.start_mission_from_hq(host, 23)
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_deployment_reposted", names)
        self.assertEqual(walks["n"], 2)
        self.assertEqual(clicks, [(999, 125)])

    def test_start_mission_press_claimed_by_temp_gate_is_reclicked(self):
        # H39 @ c15830da9/d6cfbe176: after the Pseudo resolved, mission
        # 36 was admitted and its team deployed, the driver clicked
        # StartMission at (999,125); the surface kept reporting the gate
        # enabled across whole proof windows, yet no confirmation ever
        # opened — the conversion confirmation had reopened the
        # campaign-map overlay (`campaign_map_active`), so input
        # collection was skipped and no press reached the rail while
        # `/host-debug` kept publishing the frozen mask. The driver
        # must close the overlay the player's way (Escape → Quit with
        # the commit standing; the overlay can open in walkable-hall
        # mode, where the first Escape only leaves the hall, so two
        # are sent) and re-press boundedly; a press that opens the
        # dialog is never repeated.
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", display=":99")
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.run = Path("/tmp/evidence")
        clicks = []
        rect = {"x": 979, "y": 105, "w": 41, "h": 41}

        def answer(peer, path, body, description):
            if path == "/state":
                return {"frame": 1150, "map": "sherwood",
                        "multiplayer": {"admission": "running"},
                        "campaign": {"current_mission": 36,
                                     "next_mission_idx": None}}
            # First press: the reopened campaign map owns the frame
            # (input_blocker names it; confirmation stays None). Second
            # press, after the Escape close: the dialog opens.
            return {"sherwood_hud": {
                "start_mission": rect,
                "start_mission_enabled": True,
                "input_blocker": None if len(clicks) >= 2 else "campaign_map",
                "confirmation": "start_mission" if len(clicks) >= 2 else None}}

        run.answer = mock.Mock(side_effect=answer)
        run.hq_surface = mock.Mock(
            side_effect=lambda peer, description: answer(
                peer, "/host-debug", None, description)["sherwood_hud"])
        run.dismiss_held_surface = mock.Mock(return_value=((None, 0.0), 0))
        keys = []
        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  clicks.append((x, y))), \
                mock.patch.object(suite.input_worker, "client_key",
                                  lambda display, name, evidence:
                                  keys.append(name)):
            run.start_mission_from_hq(host, 36)
        self.assertEqual(clicks, [(999, 125), (999, 125)])
        self.assertEqual(keys, ["Escape", "Escape", "Return"])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_start_mission_reclicked", names)
        self.assertIn("hq_campaign_map_escape", names)
        self.assertIn("hq_start_mission_entered", names)

    def test_start_mission_press_under_pseudo_debrief_is_dismissed_then_reclicked(self):
        # H39 fresh3 @ b353f6476 (mission 40, second Pseudo): the
        # conversion reopened the map, its pseudo-debrief timer opened
        # the PseudoDebrief page, and input_blocker published the bare
        # family name `sherwood_flow`, so the driver failed fast after
        # one press. The page advances on Return (Escape is inert
        # there) and its acknowledgement reopens the map, which Escape
        # closes. The blocker now names the variant; the driver must
        # dismiss the debrief, close the map, and re-press — never
        # guessing, never repeating a press that opened the dialog.
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", display=":99")
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.run = Path("/tmp/evidence")
        clicks = []
        rect = {"x": 979, "y": 105, "w": 41, "h": 41}
        dismissed = {"debrief": False}

        def answer(peer, path, body, description):
            if path == "/state":
                return {"frame": 2100, "map": "sherwood",
                        "multiplayer": {"admission": "running"},
                        "campaign": {"current_mission": 40,
                                     "next_mission_idx": None}}
            # First press: the pseudo debrief owns the frame. After the
            # Return dismissal the reopened map owns it through one more
            # proof window; the re-press after the first Escape close
            # still lands under the reopened map, and only the press
            # after the second close opens the dialog.
            if not dismissed["debrief"]:
                blocker = "pseudo_debrief"
            elif len(clicks) >= 3:
                blocker = None
            else:
                blocker = "campaign_map"
            return {"sherwood_hud": {
                "start_mission": rect,
                "start_mission_enabled": True,
                "input_blocker": blocker,
                "confirmation": "start_mission" if len(clicks) >= 3 else None}}

        run.answer = mock.Mock(side_effect=answer)
        run.hq_surface = mock.Mock(
            side_effect=lambda peer, description: answer(
                peer, "/host-debug", None, description)["sherwood_hud"])
        run.dismiss_held_surface = mock.Mock(return_value=((None, 0.0), 0))
        keys = []

        def client_key(display, name, evidence):
            keys.append(name)
            if name == "Return" and not dismissed["debrief"]:
                dismissed["debrief"] = True

        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "client_xtest_click",
                                  lambda display, x, y, evidence, button=1:
                                  clicks.append((x, y))), \
                mock.patch.object(suite.input_worker, "client_key",
                                  client_key):
            run.start_mission_from_hq(host, 40)
        self.assertEqual(clicks, [(999, 125), (999, 125), (999, 125)])
        self.assertEqual(
            keys, ["Return", "Escape", "Escape", "Escape", "Escape", "Return"])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_pseudo_debrief_dismissed", names)
        self.assertIn("hq_campaign_map_escape", names)
        self.assertIn("hq_start_mission_entered", names)

    def tracking_answer(self, deployment):
        """An `answer` that publishes the posted selection like the engine.

        The composition proof-reads `/host-debug` after posting its selects;
        a static surface that never shows a PC selected would read every
        requirement unheld. This mock tracks the engine's selection: the
        first read publishes the fixture as-is, later reads publish
        `selected` from what `post` selected.
        """
        live = {"selected": set(), "reads": 0, "frame": 100}

        def answer(peer, path, body, description):
            live["reads"] += 1
            if path == "/state":
                # The frame the proof polls: it starts at 100 and
                # advances with every `/host-debug` readback the driver
                # takes, so the application window opens on the poll
                # after a post while the first read still publishes the
                # fixture as-is (the single-player shape: no transport,
                # so an advanced frame alone opens the window).
                frame = live["frame"]
                live["frame"] += 1
                return {"frame": frame, "map": "sherwood",
                        "multiplayer": {"admission": "not_required"},
                        "campaign": campaign_facts(current_mission=0)}
            if live["reads"] == 1:
                return {"sherwood_hud": {"deployment": deployment}}
            published = dict(deployment)
            published["candidates"] = [
                {**candidate,
                 "selected": candidate.get("pc_id") in live["selected"]}
                for candidate in deployment.get("candidates") or []
            ]
            return {"sherwood_hud": {"deployment": published}}

        def post(peer, name, path, body, description):
            if body == "UnselectAllPcs":
                live["selected"].clear()
            elif isinstance(body, dict) and "SelectPc" in body:
                live["selected"].add(body["SelectPc"]["pc_id"]["Pc"])
            return {"ok": True}

        return answer, post

    def install_noop_dismissal(self, run):
        """The proof poll drives `dismiss_held_surface`; fixtures with no
        held popup stub it to a no-op so only its call contract is proved,
        never a real Return sweep."""
        run.dismiss_held_surface = mock.Mock(
            side_effect=lambda frame, admission, held, dismissals,
            budget, event: (held, dismissals))

    def test_hq_team_composition_selects_the_required_men_first(self):
        """The men the mission needs are selected before the quota fills.

        The Sherwood zone admits PCs in selection order until the beam-me
        quota, so a required character left behind a full quota would never
        join. The surface names who satisfies each requirement; the driver
        selects those first, then fills the rest of the party.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": False,
                "control": "Shared",
                "beam_mes": 3,
                "required_characters": [0],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 51, "profile_index": 0, "selected": True,
                     "satisfies": ["character:0"]},
                    {"pc_id": 64, "profile_index": 3, "selected": False,
                     "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "satisfies": []},
                    {"pc_id": 71, "profile_index": 7, "selected": False,
                     "satisfies": []},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        # The published `pc_id` is the bare entity index; the command
        # wire shape wraps it as the `EntityId` enum `{"Pc": N}`.
        self.assertEqual(posts, [
            ("hq_unselect", "/command", "UnselectAllPcs"),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 51}, "append": True}}),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 64}, "append": True}}),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 70}, "append": True}}),
        ])
        selected = [call.kwargs for call in run.events.event.call_args_list
                    if call.args[0] == "hq_mission_team_selected"]
        self.assertEqual(len(selected), 1)
        self.assertEqual(selected[0]["pc_ids"], [51, 64, 70])

    def test_hq_team_composition_reuses_a_pc_covering_two_requirements(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": True,
                "control": "Shared",
                "beam_mes": 2,
                "required_characters": [0],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 51, "profile_index": 0, "selected": False,
                     "satisfies": ["character:0", "action:Tie"]},
                    {"pc_id": 64, "profile_index": 3, "selected": False,
                     "satisfies": []},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        self.assertEqual(posts, [
            ("hq_unselect", "/command", "UnselectAllPcs"),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 51}, "append": True}}),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 64}, "append": True}}),
        ])
        self.assertNotIn("hq_team_requirement_unavailable",
                         [call.args[0] for call in run.events.event.call_args_list])

    def test_hq_team_composition_records_an_unavailable_requirement(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": False,
                "control": "Shared",
                "beam_mes": 2,
                "required_characters": [9],
                "required_actions": [],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 51, "profile_index": 0, "selected": False,
                     "satisfies": []},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        run.post = mock.Mock(side_effect=track_post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_team_requirement_unavailable", names)

    def test_hq_team_composition_prefers_host_owned_satisfier_over_peer_owned(self):
        """A peer-owned satisfier is never selected by the host's composition.

        H40 mission 22: the team was composed [51, 20, 66, 86, 95] and PC 66
        was seat 1's coop-assigned PC. The host's `SelectPc` for it is
        rejected by ``coop_can_select`` under Assigned control, so it never
        walked into the deployment zone and `StartMission` never enabled —
        but the walk hung a full deadline instead of naming the gap. The
        host must pick the next host-owned satisfier for the requirement.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": False,
                "beam_mes": 2,
                "control": "Assigned",
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "owning_seat": 0, "satisfies": ["action:Tie"]},
                    {"pc_id": 71, "profile_index": 6, "selected": False,
                     "owning_seat": 0, "satisfies": []},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        # The host selects the host-owned satisfier (70), not the peer's (66),
        # then fills the quota with the next host-owned man.
        self.assertEqual(posts, [
            ("hq_unselect", "/command", "UnselectAllPcs"),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 70}, "append": True}}),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 71}, "append": True}}),
        ])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_deployment_surface", names)
        self.assertNotIn("hq_team_requirement_unavailable", names)

    def test_hq_team_composition_fails_loudly_when_only_a_peer_owns_the_satisfier(self):
        """A requirement only a peer-owned PC can satisfy fails before deploy.

        Under Assigned control the host cannot select another seat's PC
        and the peer's own selection never walks it into the host's zone,
        so no driver-side select can ever admit it. The composition must
        record a named event and raise before committing — never silently
        hang on StartMission.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "beam_mes": 2,
                "control": "Assigned",
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "owning_seat": 0, "satisfies": []},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        with self.assertRaisesRegex(suite.ScenarioDeadline, "peer-owned"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_deployment_surface", names)
        self.assertIn("hq_team_requirement_peer_owned_only", names)
        detail = next(
            call.kwargs for call in run.events.event.call_args_list
            if call.args[0] == "hq_team_requirement_peer_owned_only")
        self.assertEqual(detail["requirement"], "action=Tie")
        self.assertEqual(detail["owning_seat"], 1)
        run.post.assert_not_called()

    def test_hq_team_composition_under_exclusive_fails_loudly_for_a_peer_owned_satisfier(self):
        """Exclusive cannot prove a peer-owned required PC unheld.

        `coop_can_select` under Exclusive admits any PC no other active
        seat currently holds — but the published `selected` flag follows
        the host seat only, and `initialize_coop_party` seeds each peer
        seat's selection with its assigned PC from party construction.
        The host therefore cannot prove a peer-owned PC selectable: its
        `SelectPc` may be rejected and the walk would hang. The
        composition must name the gap and fail before posting, exactly
        as under Assigned — never silently staff around it.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "beam_mes": 2,
                "control": "Exclusive",
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "owning_seat": 0, "satisfies": []},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        with self.assertRaisesRegex(suite.ScenarioDeadline, "peer-owned"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_team_requirement_peer_owned_only", names)
        detail = next(
            call.kwargs for call in run.events.event.call_args_list
            if call.args[0] == "hq_team_requirement_peer_owned_only")
        self.assertEqual(detail["requirement"], "action=Tie")
        self.assertEqual(detail["owning_seat"], 1)
        run.post.assert_not_called()

    def test_hq_team_composition_under_exclusive_selects_an_unheld_pc(self):
        """Exclusive admits an unowned PC: no seat holds it, so it is proven.

        `owning_seat` null means no seat's `assigned_character` names the
        PC; under Exclusive `coop_can_select` rejects only a PC another
        active seat currently selects, and an unowned PC is in no seat's
        initial selection. The host select is therefore provable and the
        composition selects it normally — while a peer-owned satisfier
        alongside it would still fail loudly (above).
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": False,
                "beam_mes": 2,
                "control": "Exclusive",
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": None, "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "owning_seat": 0, "satisfies": []},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        self.assertEqual(posts, [
            ("hq_unselect", "/command", "UnselectAllPcs"),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 66}, "append": True}}),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 70}, "append": True}}),
        ])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_team_requirement_peer_owned_only", names)
        self.assertNotIn("hq_team_requirement_unavailable", names)

    def test_hq_team_composition_without_control_fields_fails_before_posting(self):
        """An older binary publishing no `control` fails loudly, never staffs.

        Absent `control` (or an unknown one) proves nothing about which
        PCs the host may select; staffing blind is exactly the H40 stall,
        where the host's `SelectPc` for a peer-owned PC is rejected and
        StartMission never enables. The composition records a named event
        and raises before any post instead.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "beam_mes": 2,
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "satisfies": ["action:Tie"]},
                    {"pc_id": 70, "profile_index": 5, "selected": False,
                     "satisfies": []},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        with self.assertRaisesRegex(suite.ScenarioDeadline, "no known"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_deployment_control_unknown", names)
        run.post.assert_not_called()

    def test_hq_team_composition_with_unknown_control_fails_before_posting(self):
        """An unrecognised `control` string is an absent one: fail loudly."""
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "control": "Banana",
                "beam_mes": 2,
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": 0, "satisfies": ["action:Tie"]},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        with self.assertRaisesRegex(suite.ScenarioDeadline, "no known"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_deployment_control_unknown", names)
        run.post.assert_not_called()

    def test_hq_team_composition_under_assigned_without_owning_seat_fails_before_posting(self):
        """Assigned with an unproven owner fails loudly, never staffs blind.

        A candidate publishing no well-typed `owning_seat` (absent, null,
        bool, or non-int) cannot be proven host-selectable; under Assigned
        `coop_can_select` admits only the seat's `assigned_character`, so
        selecting it blind reintroduces the H40 stall. The composition
        records a named event and raises before any post.
        """
        for owner in (None, True, "0"):
            with self.subTest(owning_seat=owner):
                run = suite.ScenarioRun.__new__(suite.ScenarioRun)
                host = types.SimpleNamespace(seat=0, name="host")
                candidate = {"pc_id": 66, "profile_index": 3,
                             "selected": False, "satisfies": ["action:Tie"]}
                if owner is not None:
                    candidate["owning_seat"] = owner
                run.answer = mock.Mock(return_value={"sherwood_hud": {
                    "deployment": {
                        "mission_idx": 22,
                        "committed": False,
                        "control": "Assigned",
                        "beam_mes": 2,
                        "required_characters": [],
                        "required_actions": ["Tie"],
                        "team_requirements_met": False,
                        "candidates": [candidate],
                    },
                }})
                run.post = mock.Mock(return_value={"ok": True})
                run.events = types.SimpleNamespace(event=mock.Mock())

                with self.assertRaisesRegex(
                        suite.ScenarioDeadline, "no well-typed owning_seat"):
                    run.compose_hq_mission_team(host, 22)

                names = [call.args[0]
                         for call in run.events.event.call_args_list]
                self.assertIn("hq_deployment_owning_seat_unproven", names)
                run.post.assert_not_called()

    def test_hq_team_composition_unowned_satisfier_is_selectable_not_peer_owned(self):
        """An `owning_seat` of null is unowned, never labelled peer-owned.

        Diagnostics publishes `owning_seat: null` for a PC no seat owns;
        that PC is not any peer's. Under Exclusive it is in no seat's
        initial selection, so `coop_can_select` admits it and the host
        select is provable — the composition staffs it and records no
        blocked-requirement event at all. (Under Assigned a null owner
        instead fails the well-typed gate above, before any select.)
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        answer, track_post = self.tracking_answer({
                "mission_idx": 22,
                "committed": False,
                "control": "Exclusive",
                "beam_mes": 2,
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": None, "satisfies": ["action:Tie"]},
                    {"pc_id": 67, "profile_index": 4, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                ],
            })
        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            return track_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)

        run.compose_hq_mission_team(host, 22)

        # The unowned satisfier (66) is selected; the peer-owned one (67)
        # is never touched and never named a blocked requirement.
        self.assertEqual(posts, [
            ("hq_unselect", "/command", "UnselectAllPcs"),
            ("hq_select", "/command", {"SelectPc": {"pc_id": {"Pc": 66}, "append": True}}),
        ])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_team_requirement_peer_owned_only", names)
        self.assertNotIn("hq_team_requirement_unowned_only", names)

    def test_hq_team_composition_blocked_requirement_labels_first_blocked_pc(self):
        """The only-satisfier event labels by the first blocked PC's owner.

        When every satisfier is non-selectable the failure names the
        first blocked PC in roster order: `peer_owned` when it belongs
        to another seat, `unowned` when `owning_seat` is null — either
        way the composition raises before posting, and an unowned PC is
        never mislabelled as a peer's.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "control": "Exclusive",
                "beam_mes": 2,
                "required_characters": [],
                "required_actions": ["Tie"],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": 66, "profile_index": 3, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                    {"pc_id": 67, "profile_index": 4, "selected": False,
                     "owning_seat": 1, "satisfies": ["action:Tie"]},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        with self.assertRaisesRegex(suite.ScenarioDeadline, "peer-owned"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_team_requirement_peer_owned_only", names)
        self.assertNotIn("hq_team_requirement_unowned_only", names)
        detail = next(
            call.kwargs for call in run.events.event.call_args_list
            if call.args[0] == "hq_team_requirement_peer_owned_only")
        self.assertEqual(detail["requirement"], "action=Tie")
        self.assertEqual(detail["owning_seat"], 1)
        self.assertEqual(detail["pc_ids"], [66, 67])
        run.post.assert_not_called()

    def test_hq_team_composition_drops_a_candidate_without_a_numeric_pc_id(self):
        """A non-numeric `pc_id` is dropped loudly, never silently staffed.

        The published shape carries the bare entity index. Gate6 shipped
        the `EntityId` enum (`{"Pc": N}`), every candidate failed the
        numeric check, each requirement read as unavailable, and no
        select was ever posted — the HQ walk hung on StartMission.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {
                "mission_idx": 22,
                "committed": False,
                "control": "Shared",
                "beam_mes": 2,
                "required_characters": [0],
                "required_actions": [],
                "team_requirements_met": False,
                "candidates": [
                    {"pc_id": {"Pc": 51}, "profile_index": 0, "selected": False,
                     "satisfies": ["character:0"]},
                ],
            },
        }})
        run.post = mock.Mock(return_value={"ok": True})
        run.events = types.SimpleNamespace(event=mock.Mock())

        run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_candidate_without_pc_id", names)
        self.assertIn("hq_team_requirement_unavailable", names)
        run.post.assert_not_called()

    def hq_proof_run(self, selected_by_read):
        """A compose run whose `/host-debug` readback tracks the posts.

        `selected_by_read` maps a 1-based host-debug read count to the set of
        `selected: true` pc_ids that read publishes. Reads before the first
        key publish the candidates unselected. The run's `post` records the
        posted commands and flips the live selection the way the engine's
        `SelectPc`/`UnselectAllPcs` would, so a later read can publish the
        post-selection state.
        """
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        candidates = [
            {"pc_id": 51, "profile_index": 0, "selected": False,
             "owning_seat": 0, "satisfies": ["character:0"]},
            {"pc_id": 20, "profile_index": 9, "selected": False,
             "owning_seat": None, "satisfies": ["action:LittleJohnCarry"]},
            {"pc_id": 58, "profile_index": 7, "selected": False,
             "owning_seat": 1, "satisfies": ["action:Tie"]},
            {"pc_id": 73, "profile_index": 7, "selected": False,
             "owning_seat": None, "satisfies": ["action:Tie"]},
            {"pc_id": 55, "profile_index": 8, "selected": False,
             "owning_seat": None, "satisfies": []},
            {"pc_id": 63, "profile_index": 9, "selected": False,
             "owning_seat": None, "satisfies": ["action:LittleJohnCarry"]},
        ]
        live = {"selected": set()}
        reads = [0]
        posts_at = [0]
        run.dismiss_held_surface = mock.Mock(
            side_effect=lambda frame, admission, held, dismissals,
            budget, event: (held, dismissals))
        run.peers = [host]
        run.run = Path("/tmp/evidence")

        def answer(peer, path, body, description):
            reads[0] += 1
            if path == "/state":
                # The frame the proof polls, derived from the read
                # count since the last SelectPc post: the host frame
                # does not advance between a post and the readback the
                # old same-batch proof took immediately after it, and
                # only the frame-aware proof's repeated polls move it
                # past the application window.
                return {"frame": len(posts_at) - 1 + (reads[0] - posts_at[-1]),
                        "multiplayer": {"admission": "running"}}
            shown = selected_by_read(reads[0] - posts_at[-1],
                                     set(live["selected"]))
            published = []
            for candidate in candidates:
                clone = dict(candidate)
                clone["selected"] = candidate["pc_id"] in shown
                published.append(clone)
            return {"sherwood_hud": {"deployment": {
                "mission_idx": 22,
                "committed": False,
                "control": "Shared",
                "beam_mes": 5,
                "required_characters": [0],
                "required_actions": ["LittleJohnCarry", "Tie"],
                "team_requirements_met": False,
                "mission_team_indices": [],
                "candidates": published,
            }}}

        run.answer = mock.Mock(side_effect=answer)
        posts = []

        def post(peer, name, path, body, description):
            posts.append((name, path, body))
            if body == "UnselectAllPcs":
                live["selected"].clear()
            elif isinstance(body, dict) and "SelectPc" in body:
                live["selected"].add(body["SelectPc"]["pc_id"]["Pc"])
                posts_at.append(reads[0])
            return {"ok": True}

        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        return run, host, posts, live

    def test_hq_selection_proof_retries_with_the_next_satisfier(self):
        """A posted select the engine rejects retries with the next satisfier.

        H39 mission 22: the driver posted selects for [51, 20, 58, 73, 55],
        but only [51, 58, 73, 55] ever held in `seats[0].selection` — PC 20
        (the sole `LittleJohnCarry` carrier the driver picked) is
        `selected: false` in the deadline surface and char 22 never entered
        `mission_team_indices`, so `StartMission` never enabled. The walk's
        quota filled with the other four, in arrival order. The driver must
        proof-read the selection after posting: when a required carrier is
        not in-engine selected, it re-selects the next satisfier of that
        requirement (PC 63) before any deployment message is posted.
        """
        def selected_by_read(since_post, live_selected):
            # The compose-time and immediate post readbacks publish
            # nobody selected; later reads publish the live selection
            # minus PC 20, which the engine never held despite the
            # posted select — a genuine reject, judged only at the
            # proof deadline (after the partway re-post also fails).
            if since_post <= 1:
                return set()
            return live_selected - {20}

        run, host, posts, live = self.hq_proof_run(selected_by_read)

        with mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 0.3):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_selection_proof_failed", names)
        detail = next(
            call.kwargs for call in run.events.event.call_args_list
            if call.args[0] == "hq_selection_proof_failed")
        self.assertEqual(detail["pc_ids"], [20])
        self.assertEqual(detail["requirement"], "action=LittleJohnCarry")
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        # PC20 was posted twice (burst + the proof's partway re-post)
        # before the deadline judged it and PC63 took over.
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55, 20, 63])

    def test_hq_selection_proof_waits_for_the_application_window(self):
        """A select absent at frame 0 but held past post+2 is NOT a reject.

        int-h39h40-r2 mission 22: frame stayed 0 between the posts and
        the proof reads, so the old same-batch proof read PC 20 before
        its target frame (`max(now, origin) + INPUT_DELAY_FRAMES`),
        declared it failed, read PC 70 the same way, and raised before
        Tie was ever checked — Robin PC 51 had passed only because it
        was pre-selected. The frame-aware proof must poll past the
        window and then find PC 20 held, posting no retry select for it.
        """
        def selected_by_read(since_post, live_selected):
            # Nothing is published selected in the readback taken
            # immediately after a post (the int-h39h40-r2 race: frame
            # still at the post frame, the replicated command's target
            # frame not yet reached); once the proof has polled past
            # the application window the live selection (applied in
            # the pre-tick drain) is truthful.
            if since_post <= 1:
                return set()
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)

        run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_failed", names)
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        # PC 20 held once its window opened: no retry select (63) was
        # posted for LittleJohnCarry, and no partway re-post either.
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55])
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_select_reposted", names)

    def test_hq_selection_eaten_by_transition_is_reposted_and_proven(self):
        """A sole satisfier whose first select is eaten is re-posted, proven.

        H39 on 75671e253, mission 28: Robin (PC 57, the only character:0
        satisfier, published selected at compose) never held after the
        burst. The burst landed during the snapshot transition into the
        new Sherwood session; its channels were replaced at install and
        `send_input` dropped the selects (HTTP still ok) — the exact eat
        the Pseudo path already re-posts through
        (`hq_pseudo_select_reposted`). The non-Pseudo proof loop had no
        such recovery: one unheld read failed the whole composition.
        Model the eat: PC 51's first select is recorded but never lands;
        the re-post into the live session lands and proves.
        """
        def selected_by_read(since_post, live_selected):
            if since_post <= 1:
                return set()
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        original_post = run.post.side_effect
        eaten = set()

        def post(peer, name, path, body, description):
            if isinstance(body, dict) and "SelectPc" in body:
                pc_id = body["SelectPc"]["pc_id"]["Pc"]
                if pc_id == 51 and pc_id not in eaten:
                    eaten.add(pc_id)
                    posts.append((name, path, body))
                    return {"ok": True}
            return original_post(peer, name, path, body, description)

        run.post = mock.Mock(side_effect=post)
        with mock.patch.object(suite.time, "sleep"):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_selection_proof_select_reposted", names)
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        # PC 51 posted twice (eaten burst + proof-driven re-post); the
        # quota filler is unchanged and no next-satisfier retry posted.
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55, 51])

    def test_hq_selection_proof_fails_loudly_when_no_satisfier_holds(self):
        """No held satisfier for a requirement fails before deploying.

        When every `LittleJohnCarry` carrier the driver can pick is absent
        from the in-engine selection, composing must name the PCs and raise
        before `CampaignSelectNextMission`/msg1000 is ever posted — never
        commit a team the walk cannot complete and hang on `StartMission`.
        """
        def selected_by_read(since_post, live_selected):
            if since_post <= 1:
                return set()
            return live_selected - {20, 63}

        run, host, posts, live = self.hq_proof_run(selected_by_read)

        with mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 0.3):
            with self.assertRaisesRegex(suite.ScenarioDeadline, "not held"):
                run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_selection_proof_failed", names)
        self.assertTrue(any(
            isinstance(body, dict) and "DispatchStartupMessage" in body
            for _, _, body in posts) is False)

    def test_hq_selection_proof_times_out_when_the_window_never_opens(self):
        """A frame that never advances past the window times out loudly.

        With admission stuck at `waiting_for_start` the selects are
        deferred forever, so no satisfier can be proved held: the poll
        must emit the named timeout event (pc, post frame, last frame,
        admission) and fail before deploying within the patched bound —
        never hang, never accept without proof.
        """
        def selected_by_read(since_post, live_selected):
            return set(live_selected)

        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        candidates = [
            {"pc_id": 51, "profile_index": 0, "selected": False,
             "owning_seat": 0, "satisfies": ["character:0"]},
        ]
        live = {"selected": set()}

        def answer(peer, path, body, description):
            if path == "/state":
                # Frozen at frame 0, gate never opens.
                return {"frame": 0,
                        "multiplayer": {"admission": "waiting_for_start"}}
            return {"sherwood_hud": {"deployment": {
                "mission_idx": 22, "committed": False, "control": "Shared",
                "beam_mes": 1, "required_characters": [0],
                "required_actions": [], "team_requirements_met": False,
                "candidates": [
                    {**candidate,
                     "selected": candidate["pc_id"] in live["selected"]}
                    for candidate in candidates],
            }}}

        def post(peer, name, path, body, description):
            if body == "UnselectAllPcs":
                live["selected"].clear()
            elif isinstance(body, dict) and "SelectPc" in body:
                live["selected"].add(body["SelectPc"]["pc_id"]["Pc"])
            return {"ok": True}

        run.answer = mock.Mock(side_effect=answer)
        run.post = mock.Mock(side_effect=post)
        run.events = types.SimpleNamespace(event=mock.Mock())
        self.install_noop_dismissal(run)
        run.peers = [host]
        run.run = Path("/tmp/evidence")

        with mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 0.3), \
                mock.patch.object(suite.time, "sleep", lambda _s: None):
            with self.assertRaisesRegex(suite.ScenarioDeadline, "not held"):
                run.compose_hq_mission_team(host, 22)

        timeouts = [call.kwargs for call in run.events.event.call_args_list
                    if call.args[0] == "hq_selection_proof_window_timed_out"]
        # One proof window runs to its deadline (the partway re-post is
        # spent only once the window opens, which never happens here)
        # and times out loudly before the failure.
        self.assertEqual(len(timeouts), 1)
        self.assertEqual(timeouts[0]["pc_ids"], [51])
        self.assertEqual(timeouts[0]["post_frame"], 0)
        self.assertEqual(timeouts[0]["frame"], 0)
        self.assertEqual(timeouts[0]["admission"], "waiting_for_start")
        self.assertTrue(run.dismiss_held_surface.called,
                        "the proof poll drives held-surface dismissals")

    def test_hq_selection_proof_rebases_at_the_first_running_poll(self):
        """A deferred select's window is measured from gate-open, not post.

        The batch posts land while admission is `waiting_for_start`; at
        gate-open the frame jumps (resync snapshot) and the deferred
        commands are re-stamped from the flush frame. Measuring from
        the pre-gate post frame would open the window instantly at the
        jump and false-reject; the proof must rebase `post_frame` at
        the first running poll and only judge past flush + delay.
        """
        def selected_by_read(since_post, live_selected):
            # Held only once the frame-aware proof has polled past its
            # rebased window (several reads since the last post).
            if since_post <= 3:
                return set()
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        # Gate-open model: waiting (frame 0) until the first proof poll
        # after the batch posts, then running at a resync-jumped frame.
        original_answer = run.answer.side_effect
        state_reads = [0]

        def answer(peer, path, body, description):
            if path == "/state":
                state_reads[0] += 1
                # The post-time capture (first /state read) still sees
                # the waiting gate at frame 0; every later poll sees
                # running at the jumped snapshot frame 500, advancing
                # one frame per read thereafter.
                if state_reads[0] == 1:
                    return {"frame": 0,
                            "multiplayer": {"admission": "waiting_for_start"}}
                return {"frame": 500 + state_reads[0],
                        "multiplayer": {"admission": "running"}}
            return original_answer(peer, path, body, description)

        run.answer = mock.Mock(side_effect=answer)

        run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_failed", names)
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55])

    def test_hq_selection_proof_accepts_not_required_admission(self):
        """`not_required` (no gate) opens the window with the +2 margin.

        A single-player host publishes no running phase; its admission
        is `not_required`. That is running-equivalent for application:
        the window opens past post + INPUT_DELAY_FRAMES (never on a
        bare frame advance), and a PC held by then proves.
        """
        def selected_by_read(since_post, live_selected):
            if since_post <= 1:
                return set()
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        original_answer = run.answer.side_effect
        state_reads = [0]

        def answer(peer, path, body, description):
            if path == "/state":
                state_reads[0] += 1
                return {"frame": 40 + state_reads[0],
                        "multiplayer": {"admission": "not_required"}}
            return original_answer(peer, path, body, description)

        run.answer = mock.Mock(side_effect=answer)

        run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_failed", names)
        self.assertNotIn("hq_selection_proof_window_timed_out", names)

    def test_hq_selection_proof_keeps_polling_until_the_deadline(self):
        """A select held late but before the deadline still proves.

        Evidence case-H40-f89d7b012044 mission 22: PC20's select posted ok
        at 176.474, the proof judged a genuine reject at window-open +
        one settled re-read (177.405, two settled reads), and the same
        select held by the 178.091 team list — the old proof judged
        reject more than a second before the apply landed. The proof
        must keep polling after the window opens and return True the
        moment the PC is seen held, at any point before the deadline.
        """
        def selected_by_read(since_post, live_selected):
            # PC20 is absent from its first window-open readbacks and
            # lands only on the 24th poll after its post; every other PC
            # holds as soon as its own window opens.
            if 20 in live_selected and since_post < 24:
                return live_selected - {20}
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        with mock.patch.object(suite.time, "sleep", lambda _s: None):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_failed", names)
        self.assertNotIn("hq_selection_proof_window_timed_out", names)
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        # PC20 proved without a re-post: the late apply was proof
        # enough, so no retry select (63) and no duplicate PC20 post.
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55])

    def test_hq_selection_proof_fails_at_the_deadline_after_one_repost(self):
        """A PC the engine rejects on every apply fails at the deadline.

        The proof keeps polling until `HQ_SELECTION_PROOF_WINDOW_S`
        expires — it never judges reject at the first settled window
        read — re-posts the select once partway (a post eaten by a
        session transition looks exactly like this), and returns False
        only at the deadline, so the caller tries the next satisfier.
        """
        def selected_by_read(since_post, live_selected):
            if since_post <= 1:
                return set()
            return live_selected - {20}

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        # Virtual clock: `held_after_application` reads only
        # `time.monotonic`, and its sleep is a no-op here, so under the
        # real clock how many polls fit before the 1 s deadline (and
        # therefore whether the half-way re-post is reached) races the
        # machine (25/5 loop failures, all in this test). The clock
        # advances only when the driver sleeps, by the slept amount, so
        # polls walk 0.1 s steps exactly as the production loop does:
        # the re-post fires at the half-way mark and the deadline
        # judges after it, deterministically, at any host speed.
        clock = [1000.0]

        def monotonic():
            return clock[0]

        def sleep(seconds):
            clock[0] += seconds

        with mock.patch.object(suite, "HQ_SELECTION_PROOF_WINDOW_S", 1.0), \
                mock.patch.object(suite.time, "sleep", sleep), \
                mock.patch.object(suite.time, "monotonic", monotonic):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("hq_selection_proof_failed", names)
        detail = next(
            call.kwargs for call in run.events.event.call_args_list
            if call.args[0] == "hq_selection_proof_failed")
        self.assertEqual(detail["pc_ids"], [20])
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        # PC20 was posted twice — the burst post plus exactly one
        # partway re-post — then the proof failed it at the deadline and
        # the walk moved on to the next satisfier, PC63.
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55, 20, 63])

    def test_hq_selection_proof_held_on_first_read_posts_no_repost(self):
        """A PC held at its first window-open read proves with no re-post.

        Pair of `test_hq_selection_proof_fails_at_the_deadline_after_one_repost`:
        the partway re-post fires only while the PC is still unheld, so
        an instantly-held select is never posted twice.
        """
        def selected_by_read(since_post, live_selected):
            return set(live_selected)

        run, host, posts, live = self.hq_proof_run(selected_by_read)
        with mock.patch.object(suite.time, "sleep", lambda _s: None):
            run.compose_hq_mission_team(host, 22)

        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("hq_selection_proof_failed", names)
        selected_posts = [body["SelectPc"]["pc_id"]["Pc"] for _, _, body in posts
                          if isinstance(body, dict) and "SelectPc" in body]
        self.assertEqual(selected_posts, [51, 20, 58, 73, 55])

    def test_hq_team_composition_is_a_no_op_without_a_matching_surface(self):
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host")
        run.answer = mock.Mock(return_value={"sherwood_hud": {
            "deployment": {"mission_idx": 31, "candidates": [{"pc_id": 51}]}}})
        run.post = mock.Mock()
        run.events = types.SimpleNamespace(event=mock.Mock())

        run.compose_hq_mission_team(host, 22)

        run.post.assert_not_called()

    def make_readback_run(self, *, peers=1):
        """A readback run whose poll runs the real keep_moving press."""
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        run.run = Path("/tmp/evidence")
        run.expanded = {"campaign": True}
        run.latest = {
            0: state(campaign_facts(current_mission=0, awaiting_choice=True,
                                    suggested_choice=20,
                                    accessible_mission_indices=[20]),
                     map="sherwood", frame=0,
                     multiplayer={"admission": "running", "desync_count": 0}),
        }
        run.peers = [
            types.SimpleNamespace(seat=seat, name=f"peer{seat}",
                                  display=f":10{seat}", alive=lambda: True)
            for seat in range(peers)
        ]
        run.last_frame = 0
        run.last_presented = 0.0
        run.dismissals = 0
        run.post_terminal_dismissals = 2
        run.hq_dismissals = 0
        run.modal_announcements = 0
        run.dismissed_modal_announcements = 0
        run.modal_events_cursor = 0
        run.terminal_page_seen = True
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.poll = mock.Mock(side_effect=lambda: suite.ScenarioRun.keep_moving(run))
        return run

    def pending_deployment(self):
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=20, accessible_mission_indices=[20])
        return state(facts, map="sherwood", frame=0)

    def admitted_deployment(self):
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=20, accessible_mission_indices=[],
                               next_mission_idx=20)
        return state(facts, map="sherwood", frame=3)

    def test_deployment_readback_presses_at_most_once_per_peer_per_iteration(self):
        """One bounded press source per iteration, not two.

        The readback used to run an unbounded frame-stall press and then the
        budgeted HQ press in the same iteration, so a held popup got a double
        Return. Exactly one dismissal per peer per iteration now.
        """
        run = self.make_readback_run(peers=2)
        dismiss = mock.Mock(return_value={"windows": [1], "refused": [], "destroyed": []})
        reads = []

        def read(*args):
            reads.append(1)
            return self.pending_deployment() if len(reads) < 3 else self.admitted_deployment()

        run.answer = mock.Mock(side_effect=read)
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", dismiss):
            run.await_deployment_admission(self.pending_deployment(), 20, run.peers[0])
        self.assertEqual(len(reads), 3)
        for peer in run.peers:
            self.assertEqual(
                sum(1 for call in dismiss.call_args_list if call.args[0] == peer.display),
                len(reads))

    def test_deployment_readback_budget_bounds_the_total_presses(self):
        """A popup that never clears is pressed a bounded number of times."""
        run = self.make_readback_run()
        run.answer = mock.Mock(return_value=self.pending_deployment())
        dismiss = mock.Mock(return_value={"windows": [1], "refused": [], "destroyed": []})
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite, "DEPLOYMENT_READBACK_S", 100), \
                mock.patch.object(suite.time, "monotonic",
                                  side_effect=itertools.count(0, 1)), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", dismiss):
            with self.assertRaises(suite.ScenarioDeadline):
                run.await_deployment_admission(self.pending_deployment(), 20, run.peers[0])
        self.assertEqual(dismiss.call_count, suite.HQ_DISMISSAL_BUDGET)

    def test_deployment_readback_rearms_the_shared_budget_for_a_held_popup(self):
        """An earlier HQ visit's spent budget does not silence this window.

        The readback is a new held surface, so it re-arms the same counters
        keep_moving spends instead of carrying a private budget.
        """
        run = self.make_readback_run(peers=2)
        run.dismissals = suite.MAX_DISMISSALS
        run.hq_dismissals = suite.HQ_DISMISSAL_BUDGET
        dismiss = mock.Mock(return_value={"windows": [1], "refused": [], "destroyed": []})
        presses_at_first_read = []

        def read(*args):
            presses_at_first_read.append(dismiss.call_count)
            return (self.pending_deployment() if len(presses_at_first_read) < 2
                    else self.admitted_deployment())

        run.answer = mock.Mock(side_effect=read)
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", dismiss):
            run.await_deployment_admission(self.pending_deployment(), 20, run.peers[0])
        self.assertEqual(presses_at_first_read[0], len(run.peers))

    def test_deployment_readback_fails_closed_when_the_hq_never_admits_it(self):
        """No published HQ admission means no choice event and no invented entry.

        The readback is bounded, reads only `/state`, and refuses to record an
        admission when the game never publishes one — the same fail-closed rule
        as the campaign_choice event readback.
        """
        facts = campaign_facts(current_mission=0, awaiting_choice=True,
                               suggested_choice=20, accessible_mission_indices=[20])
        sample = state(facts, map="sherwood")
        run = suite.ScenarioRun.__new__(suite.ScenarioRun)
        host = types.SimpleNamespace(seat=0, name="host", alive=lambda: True)
        run.peers = [host]
        run.trace = []
        run.choices = []
        run.latest = {0: {"frame": 0}}
        run.events_cursor = 0
        run.events = types.SimpleNamespace(event=mock.Mock())
        run.poll = mock.Mock()
        run.wait_for_cursors = mock.Mock()
        run.post = mock.Mock(return_value={"ok": True})
        run.answer = mock.Mock(return_value=sample)
        step = suite.campaign_walk_step(sample, "won")

        with mock.patch.object(suite.time, "sleep"), \
                mock.patch.object(suite.time, "monotonic",
                                  side_effect=itertools.count(0, 1)), \
                mock.patch.object(suite, "DEPLOYMENT_READBACK_S", 0.5):
            with self.assertRaises(suite.ScenarioDeadline) as caught:
                run.commit_choice(sample, step, host)

        self.assertIn("20", str(caught.exception))
        self.assertIn("HQ deployment admission", str(caught.exception))
        names = [call.args[0] for call in run.events.event.call_args_list]
        self.assertNotIn("campaign_deployment_admitted", names)
        self.assertEqual(run.choices, [])


class KeepMovingCampaignHandoffTest(unittest.TestCase):
    """After a campaign mission's leaderboard notice clears, the next mission's story scrolls are dismissed."""

    def make_run(self, *, campaign):
        with tempfile.TemporaryDirectory() as directory:
            run = suite.ScenarioRun.__new__(suite.ScenarioRun)
            run.run = Path(directory)
            run.expanded = {"campaign": campaign}
            run.latest = {
                0: state(campaign_facts(current_mission=30), frame=18, map="Nottingham",
                         multiplayer={"admission": "running", "desync_count": 0,
                                      "begin_sim_frame": 0, "last_compared_hash_frame": None}),
                1: state(None, frame=18, map="Nottingham",
                         multiplayer={"admission": "running", "desync_count": 0,
                                      "begin_sim_frame": 0, "last_compared_hash_frame": 0}),
            }
            run.peers = [
                types.SimpleNamespace(seat=0, name="host", display=":101", alive=lambda: True),
                types.SimpleNamespace(seat=1, name="peer1", display=":102", alive=lambda: True),
            ]
            run.last_frame = 18
            run.last_presented = 0.0
            run.dismissals, run.post_terminal_dismissals = 6, 1
            run.hq_dismissals = 0
            run.modal_announcements = 0
            run.dismissed_modal_announcements = 0
            run.modal_events_cursor = 0
            run.terminal_page_seen = True
            run.events = types.SimpleNamespace(event=mock.Mock())
            return run

    def test_a_campaign_mission_dismisses_story_scrolls_after_the_leaderboard_notice(self):
        run = self.make_run(campaign=True)
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome) as dismiss:
            run.keep_moving()
        self.assertEqual(run.dismissals, 0)
        self.assertEqual(dismiss.call_count, 2)

    def test_a_campaign_hq_still_dismisses_a_story_popup_within_a_budget(self):
        run = self.make_run(campaign=True)
        # Returning to the HQ leaves the map on screen with a synchronized
        # story popup that holds frame 0 until every seat acknowledges it.
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        self.assertEqual(dismiss.call_count, 2)
        self.assertEqual(run.hq_dismissals, 1)

    def test_a_throttled_hq_call_does_not_spend_the_dismissal_budget(self):
        """The HQ budget bounds Return presses, not how often the poll loop runs.

        A call throttled by SURFACE_RETRY_S sends nothing, so it must not
        consume the press budget; otherwise the budget is gone within a few
        polls and the story popup that holds frame 0 is never dismissed.
        """
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        run.last_presented = suite.time.monotonic()
        with mock.patch.object(suite, "SURFACE_RETRY_S", 60), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
            run.keep_moving()
        dismiss.assert_not_called()
        self.assertEqual(run.hq_dismissals, 0)

    def test_a_frame_advance_rearms_the_hq_dismissal_budget(self):
        """A new held page gets its own bounded presses.

        The HQ intro is a chain of story popups; each one holds a later frame.
        A budget that never re-arms after the frame moves stops dismissing part
        way through the chain, exactly when a later page needs its Return.
        """
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        run.hq_dismissals = suite.HQ_DISMISSAL_BUDGET
        run.last_frame = run.latest[0]["frame"] - 1
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        self.assertEqual(run.hq_dismissals, 0)
        dismiss.assert_not_called()

    def test_a_frame_advance_rearms_the_surface_dismissal_budget(self):
        """A multi-mission walk gets a fresh press budget on each held page.

        `dismissals` bounds presses on one held page, but it was never
        re-armed when the frame moved, so a long campaign spent it within its
        first missions and a later mission's opening PopupText held the frame
        with no Return left to send.
        """
        run = self.make_run(campaign=True)
        run.post_terminal_dismissals = 2
        run.dismissals = suite.MAX_DISMISSALS
        run.last_frame = run.latest[0]["frame"] - 1
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        self.assertEqual(run.dismissals, 0)
        dismiss.assert_not_called()

    def test_a_new_popup_in_one_held_frame_gets_its_own_dismissal_budget(self):
        """A chained popup re-arms the budget without the frame moving.

        Two synchronized PopupText pages can open back to back while the frame
        stays held. The second page is a new announced modal, so it gets its own
        bounded presses instead of inheriting the first page's spent budget.
        """
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        run.modal_announcements = 1
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome) as dismiss:
            for _ in range(suite.HQ_DISMISSAL_BUDGET):
                run.keep_moving()
            spent = dismiss.call_count
            run.keep_moving()
            self.assertEqual(dismiss.call_count, spent)
            run.modal_announcements = 2
            run.keep_moving()
        self.assertGreater(dismiss.call_count, spent)
        self.assertEqual(run.hq_dismissals, 1)

    def test_a_single_popup_that_never_closes_still_hits_the_cap(self):
        """Re-arming per announcement must not make one stuck page unbounded."""
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        run.modal_announcements = 1
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome) as dismiss:
            for _ in range(suite.HQ_DISMISSAL_BUDGET + 3):
                run.keep_moving()
        self.assertEqual(run.hq_dismissals, suite.HQ_DISMISSAL_BUDGET)
        self.assertEqual(dismiss.call_count, 2 * suite.HQ_DISMISSAL_BUDGET)

    def test_modal_announcements_are_counted_from_the_host_event_ring(self):
        run = self.make_run(campaign=True)
        run.peers[0].port = 1234
        page = {"next_seq": 7, "events": [
            {"seq": 5, "kind": "modal_announced", "detail": {"modal": "PopupText { text_id: 1 }"}},
            {"seq": 6, "kind": "modal_acked", "detail": {"modal": "PopupText { text_id: 1 }"}},
        ]}
        with mock.patch.object(suite, "request", return_value=page) as request:
            run.refresh_modal_announcements()
        self.assertEqual(run.modal_announcements, 1)
        self.assertEqual(run.modal_events_cursor, 7)
        request.assert_called_once()

    def test_a_campaign_hq_stops_after_its_dismissal_budget(self):
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0)
        run.post_terminal_dismissals = 2
        run.hq_dismissals = suite.HQ_DISMISSAL_BUDGET
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        dismiss.assert_not_called()

    def test_a_non_campaign_row_still_stops_after_two_post_terminal_dismissals(self):
        run = self.make_run(campaign=False)
        run.post_terminal_dismissals = 2
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome) as dismiss:
            run.keep_moving()
        self.assertEqual(run.dismissals, 6)
        dismiss.assert_not_called()

    def test_the_hq_still_dismisses_a_story_popup_within_a_budget(self):
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0, awaiting_choice=True)
        run.post_terminal_dismissals = 2
        run.hq_dismissals = 0
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        self.assertEqual(dismiss.call_count, 2)
        self.assertEqual(run.hq_dismissals, 1)

    def test_the_hq_stops_dismissing_after_its_budget(self):
        run = self.make_run(campaign=True)
        run.latest[0]["campaign"] = campaign_facts(current_mission=0, awaiting_choice=True)
        run.post_terminal_dismissals = 2
        run.hq_dismissals = suite.HQ_DISMISSAL_BUDGET
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value={"windows": [1], "refused": [], "destroyed": []}) as dismiss:
            run.keep_moving()
        dismiss.assert_not_called()

    def test_a_frame_advance_resets_the_dismissal_budgets(self):
        """The budget bounds one stalled surface, not the whole run.

        A campaign revisits the HQ and shows several story scrolls; once a
        press has moved the frame, the surface answered and the next stall
        deserves its own bounded budget instead of inheriting an exhausted one.
        """
        run = self.make_run(campaign=True)
        run.dismissals = suite.MAX_DISMISSALS
        run.hq_dismissals = suite.HQ_DISMISSAL_BUDGET
        run.latest[0]["frame"] = 19
        run.keep_moving()
        self.assertEqual(run.dismissals, 0)
        self.assertEqual(run.hq_dismissals, 0)
    def test_two_chained_popups_in_one_held_frame_are_both_dismissed(self):
        """A chained second page re-arms the held-surface budget.

        Sherwood entry chains PopupText 0, 1, 2... like mission 21 did,
        all holding the one frame. The budget resets only on a frame
        change, so page 1 spends it and page 2 -- announced while the
        frame stays held -- gets no Return and the wait false-fails on
        its timeout. `dismiss_held_surface` (the proof poll, the
        StartMission readiness/entry waits) must re-arm per newly
        announced story page, the same announcement-counting source
        `keep_moving` uses, so both pages are dismissed within budget.
        """
        run = self.make_run(campaign=True)
        # The ring announces page 2 exactly once, when the dismissal of
        # page 1 completes (the refresh on the poll after the spend).
        refreshes = []
        def announce_second_page_once():
            refreshes.append(1)
            if len(refreshes) > suite.HQ_DISMISSAL_BUDGET:
                run.modal_announcements += 1
        run.refresh_modal_announcements = mock.Mock(
            side_effect=announce_second_page_once)
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings",
                                  return_value=outcome) as dismiss:
            held = (run.latest[0]["frame"], 0.0)
            dismissals = 0
            # Page 1 spends the whole HQ budget.
            for _ in range(suite.HQ_DISMISSAL_BUDGET):
                held, dismissals = run.dismiss_held_surface(
                    run.latest[0]["frame"], "running", held, dismissals,
                    suite.HQ_DISMISSAL_BUDGET, "held_dismissed")
            spent = dismiss.call_count
            self.assertEqual(spent, 2 * suite.HQ_DISMISSAL_BUDGET)
            # Page 2 is announced (the refresh the dismissal runs) while
            # the frame stays held: it gets a budget of its own.
            held, dismissals = run.dismiss_held_surface(
                run.latest[0]["frame"], "running", held, dismissals,
                suite.HQ_DISMISSAL_BUDGET, "held_dismissed")
            self.assertEqual(dismissals, 1)
            self.assertGreater(dismiss.call_count, spent)

    def test_one_held_page_that_never_closes_still_hits_its_cap(self):
        """Re-arming per announcement must not unbound one stuck page.

        One page is announced once, so after the budget the held
        dismissal stops sending Return and the wait fails loudly on its
        own deadline instead of peppering the map forever.
        """
        run = self.make_run(campaign=True)
        run.refresh_modal_announcements = mock.Mock()
        outcome = {"windows": [1], "refused": [], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings",
                                  return_value=outcome) as dismiss:
            held = (run.latest[0]["frame"], 0.0)
            dismissals = 0
            for _ in range(suite.HQ_DISMISSAL_BUDGET + 3):
                held, dismissals = run.dismiss_held_surface(
                    run.latest[0]["frame"], "running", held, dismissals,
                    suite.HQ_DISMISSAL_BUDGET, "held_dismissed")
        self.assertEqual(dismissals, suite.HQ_DISMISSAL_BUDGET)
        self.assertEqual(dismiss.call_count, 2 * suite.HQ_DISMISSAL_BUDGET)

    def test_keep_moving_records_a_refusal_as_a_failed_dismissal(self):
        run = self.make_run(campaign=True)
        outcome = {"windows": [], "refused": [42], "destroyed": []}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome):
            run.keep_moving()
        events = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("surface_dismissal_failed", events)
        self.assertNotIn("surface_nothing_to_dismiss", events)

    def test_keep_moving_records_destroyed_targets_as_nothing_to_dismiss(self):
        run = self.make_run(campaign=True)
        outcome = {"windows": [], "refused": [], "destroyed": [42]}
        with mock.patch.object(suite, "SURFACE_RETRY_S", 0), \
                mock.patch.object(suite.input_worker, "dismiss_briefings", return_value=outcome):
            run.keep_moving()
        events = [call.args[0] for call in run.events.event.call_args_list]
        self.assertIn("surface_nothing_to_dismiss", events)
        self.assertNotIn("surface_dismissal_failed", events)


class H36DesyncBindingTest(unittest.TestCase):
    """H36 is the continuous campaign row; a recovered desync is still a desync."""

    def test_H36_declares_zero_desync_and_a_hash_chain(self):
        defaults, scenarios = scenario_corpus.load_corpus()
        contract = scenario_corpus.load_contract()
        self.assertEqual(scenario_corpus.validate(defaults, scenarios, contract), [])
        tokens = {scenario_corpus.canonical(item)
                  for item in scenarios["H36"][1]["expect"]}
        self.assertIn("log(absent=multiplayer DESYNC:,count=0)", tokens)
        self.assertIn("hash-chain(every=25,include_transitions=true)", tokens)


if __name__ == "__main__":
    unittest.main()
