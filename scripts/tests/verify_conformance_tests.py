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
        if self.buggy and out[0] == "full":
            return ("joined", out[1] + [30], out[2])  # injected capacity violation
        return out


class VerifyConformanceTests(unittest.TestCase):
    def test_bfs_distinguishes_exhausted_space_budget_and_counterexample(self):
        ok = conf.check_bfs_conformance(
            conf.RoomsModel,
            lambda: _Adapter(conf.RoomsModel()),
            max_depth=3,
            max_states=500,
            max_transitions=5000,
        )
        self.assertEqual(ok.status, "exhausted_space")

        budget = conf.check_bfs_conformance(
            conf.RoomsModel,
            lambda: _Adapter(conf.RoomsModel()),
            max_depth=5,
            max_states=500,
            max_transitions=3,
        )
        self.assertEqual(budget.status, "budget_exhausted")

        cex = conf.check_bfs_conformance(
            conf.RoomsModel,
            lambda: _Adapter(conf.RoomsModel(), buggy=True),
            max_depth=4,
            max_states=500,
            max_transitions=5000,
        )
        self.assertEqual(cex.status, "counterexample")
        self.assertEqual(cex.diverging_action, ("join", (1, 30)))
        self.assertEqual(cex.expected, ("full", [10, 20], []))
        self.assertEqual(cex.actual, ("joined", [10, 20, 30], []))
        self.assertGreaterEqual(len(cex.sequence), 3)

    def test_agent_model_handles_restart_and_dedup(self):
        m = conf.AgentModel()
        m, out1 = m.step(("create", 1, "alpha"))
        self.assertEqual(out1, ("completed_new", 1))
        m, out2 = m.step(("create", 1, "alpha"))
        self.assertEqual(out2, ("completed", 1))
        m, out3 = m.step(("create", 1, "other"))
        self.assertEqual(out3, ("conflict", 1))
        m, out4 = m.step(("timeout_reread", 2, "slow:delay"))
        self.assertEqual(out4, ("timed_out", 1))
        m, out5 = m.step(("restart", 0, ""))
        self.assertEqual(out5, ("recovered", 1))
        m, out6 = m.step(("create", 1, "alpha"))
        self.assertEqual(out6, ("completed", 1))


if __name__ == "__main__":
    unittest.main()
