import ast
from collections import Counter
import inspect
from pathlib import Path
import unittest
from unittest import mock

import verify_scalar_aot


def called_verify_functions(func):
    tree = ast.parse(inspect.getsource(func))
    calls = []
    for node in ast.walk(tree):
        if isinstance(node, ast.Call) and isinstance(node.func, ast.Name):
            if node.func.id.startswith("verify_"):
                calls.append(node.func.id)
    return calls


class VerifyScalarAotEntryTests(unittest.TestCase):
    def test_full_entry_covers_every_incremental_regression_group_once(self):
        incremental = called_verify_functions(verify_scalar_aot.run_regressions)
        full = called_verify_functions(verify_scalar_aot.main)
        incremental_counts = Counter(incremental)
        full_counts = Counter(full)

        self.assertGreater(len(incremental), 0)
        missing = sorted(set(incremental_counts) - set(full_counts))
        self.assertEqual(
            missing,
            [],
            f"full verify_scalar_aot.main() is missing incremental regression groups: {missing}",
        )
        for group in incremental_counts:
            self.assertEqual(
                incremental_counts[group],
                1,
                f"incremental entry should invoke {group} exactly once",
            )
            self.assertEqual(
                full_counts[group],
                1,
                f"full entry should invoke {group} exactly once",
            )

    def test_check_regressions_dispatch_invokes_all_groups_with_isolated_contracts_dir(self):
        recorded = []
        directories = {}

        def make_double(name):
            def double(directory):
                recorded.append(name)
                directories[name] = Path(directory)
                self.assertTrue(Path(directory).is_dir())
            return double

        groups = called_verify_functions(verify_scalar_aot.run_regressions)
        with mock.patch.multiple(
            verify_scalar_aot,
            **{name: make_double(name) for name in groups},
        ):
            verify_scalar_aot.dispatch(["--check-regressions"])

        self.assertEqual(recorded, groups)
        self.assertNotEqual(
            directories["verify_actor_contracts"],
            directories["verify_list_message_roots"],
        )
        self.assertEqual(
            directories["verify_actor_contracts"].parent,
            directories["verify_list_message_roots"],
        )

    def test_regression_failure_propagates_nonzero(self):
        groups = called_verify_functions(verify_scalar_aot.run_regressions)
        for failing in groups:
            def make_double(name, target=failing):
                def double(_directory):
                    if name == target:
                        raise AssertionError(f"{name} failed")
                return double

            with mock.patch.multiple(
                verify_scalar_aot,
                **{name: make_double(name) for name in groups},
            ):
                with self.assertRaisesRegex(AssertionError, f"{failing} failed"):
                    verify_scalar_aot.dispatch(["--check-regressions"])

    def test_default_dispatch_calls_main_and_not_regressions_shortcut(self):
        with (
            mock.patch.object(verify_scalar_aot, "main") as mock_main,
            mock.patch.object(verify_scalar_aot, "run_regressions") as mock_regressions,
        ):
            verify_scalar_aot.dispatch([])

        mock_main.assert_called_once_with()
        mock_regressions.assert_not_called()


if __name__ == "__main__":
    unittest.main()
