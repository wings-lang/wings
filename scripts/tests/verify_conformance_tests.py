import sys
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(SCRIPTS_DIR))

import verify_conformance as conf


class _Adapter:
    def __init__(self, model, buggy=False):
        self.model = model
        self.buggy = buggy

    def step(self, action):
        self.model, out = self.model.step(action)
        if self.buggy and out == ("full", 2):
            return ("joined", 3)  # injected capacity violation
        return out


class VerifyConformanceTests(unittest.TestCase):
    def test_bfs_distinguishes_exhausted_space_budget_and_counterexample(self):
        ok = conf.check_bfs_conformance(
            conf.RoomsModel, lambda: _Adapter(conf.RoomsModel()), max_depth=3, max_states=500, max_transitions=5000
        )
        self.assertEqual(ok.status, "exhausted_space")

        budget = conf.check_bfs_conformance(
            conf.RoomsModel, lambda: _Adapter(conf.RoomsModel()), max_depth=5, max_states=500, max_transitions=3
        )
        self.assertEqual(budget.status, "budget_exhausted")

        cex = conf.check_bfs_conformance(
            conf.RoomsModel, lambda: _Adapter(conf.RoomsModel(), buggy=True), max_depth=4, max_states=500, max_transitions=5000
        )
        self.assertEqual(cex.status, "counterexample")
        self.assertEqual(cex.diverging_action, ("join", (1, "c")))
        self.assertEqual(cex.expected, ("full", 2))
        self.assertEqual(cex.actual, ("joined", 3))
        self.assertGreaterEqual(len(cex.sequence), 3)

    def test_agent_model_handles_restart_and_dedup(self):
        res = conf.check_bfs_conformance(
            conf.AgentModel, lambda: _Adapter(conf.AgentModel()), max_depth=4, max_states=500, max_transitions=5000
        )
        self.assertEqual(res.status, "exhausted_space")


if __name__ == "__main__":
    unittest.main()
