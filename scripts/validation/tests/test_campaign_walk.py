"""Pure campaign-walk decisions and the H39 process-row binding (issue #110).

The step function is a function of the host's published `/state` facts and the
driver's planned mission result: it never computes mission order. The corpus
binding test reads the same document the process suite reads, so a row that
claims the full walk must declare the assertions that prove it.
"""

from pathlib import Path
import sys
import unittest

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

    def test_mission_count_comes_from_the_published_catalogue(self):
        expectation = {"assert": "mission", "peers": [0, 1], "count_from_campaign": True}
        record = self.record(mission_count=3)
        record["trace"] = [
            ({"seat": seat, "role": "host" if seat == 0 else "client"},
             {"map": name, "campaign": campaign_facts(current_mission=index, mission_count=3)
              if seat == 0 else None})
            for seat in (0, 1)
            for index, name in enumerate(("sherwood", "leicester", "nottingham"))
        ]
        record["latest"] = {0: {"map": "nottingham"}, 1: {"map": "nottingham"}}
        ok, detail, observed = suite.evaluate_expectation(expectation, record)
        self.assertTrue(ok, detail)
        self.assertEqual(observed["count"], 3)
        self.assertEqual(observed["source"], "campaign.mission_count")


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


if __name__ == "__main__":
    unittest.main()
