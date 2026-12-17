import json
from pathlib import Path
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

import verify_smoke as smoke


class IncrementalSmoke(unittest.TestCase):
    def test_smoke_uses_built_binaries_trusted_bundle_and_expected_counter_replies(self):
        with tempfile.TemporaryDirectory(prefix="wings-smoke-test-") as temporary:
            target = Path(temporary).resolve()
            for filename in ("wings", "wings-vm", "examples/mvp_runtime"):
                executable = target / "debug" / filename
                executable.parent.mkdir(parents=True, exist_ok=True)
                executable.touch()
            responses = [{"reply": 0}, {"reply": 3}, {"reply": 7}, {"accepted": True},
                         {"accepted": True}, {"reply": 12}, {"reply": None}]
            counter_output = "\n".join(json.dumps(value) for value in responses)
            gc_output = '{"reply":1}\n{"reply":2}\n'
            shrink_responses = [
                {"reply": {"head": {"string": "seed"}, "count": 1}},
                {"reply": {"head": {"string": "seed.6.5.4.3.2.1!0!1!2!3!4!5"}, "count": 7}},
            ]
            shrink_output = "\n".join(json.dumps(value) for value in shrink_responses)
            results = [
                SimpleNamespace(stdout=value)
                for value in ("", counter_output, "", gc_output, gc_output, "", '{"reply":27}',
                              "", shrink_output, "", "session passed")
            ]
            with patch("sys.argv", ["verify_smoke.py", "--target-dir", str(target)]), patch.object(
                smoke.aot, "command", side_effect=results
            ) as command, patch.object(smoke.verify_rooms, "verify") as rooms, patch.object(
                smoke.verify_agent, "verify"
            ) as agent, patch.object(
                smoke.verify_gateway, "verify"
            ) as gateway, patch.object(
                smoke, "verify_module_identities"
            ) as identities, patch.object(
                smoke, "verify_native"
            ) as native, patch.object(
                smoke, "verify_packages"
            ) as packages, patch.object(
                smoke, "verify_executable"
            ) as standalone:
                smoke.main()
            rooms.assert_called_once()
            native.assert_called_once_with(target / "debug/wings", target / "debug/wings-vm", rooms.call_args.args[2].parent)
            identities.assert_called_once_with(target / "debug/wings", target / "debug/wings-vm", rooms.call_args.args[2].parent)
            packages.assert_called_once_with(target / "debug/wings")
            agent.assert_called_once()
            gateway.assert_called_once_with(target / "debug/wings-vm", rooms.call_args.args[2].parent)
            self.assertEqual(rooms.call_args.args[:2], (target / "debug/wings", target / "debug/wings-vm"))
            standalone.assert_called_once_with(target / "debug/wings", rooms.call_args.args[2].parent)
            self.assertEqual(command.call_count, 11)
            for call, mode in zip(command.call_args_list[3:5], ("run", "serve")):
                self.assertEqual(call.args[0][1], mode)
                self.assertNotIn("--heap-records", call.args[0])
            arguments = command.call_args_list[-1].args[0]
            self.assertEqual(arguments[1], "--trusted")
            self.assertEqual(arguments[-1], target / "debug/wings-vm")

    def test_package_smoke_requires_frozen_archives_and_complete_replies(self):
        with patch.object(smoke.aot, "command", return_value=SimpleNamespace(stdout="")) as command:
            with self.assertRaisesRegex(ValueError, "unexpected frozen package replies"):
                smoke.verify_packages("wings")
        self.assertEqual(command.call_args.args[0], ["wings", "run", smoke.aot.ROOT / "examples/packages", "--frozen"])

    def test_smoke_requires_built_executables(self):
        with tempfile.TemporaryDirectory(prefix="wings-smoke-missing-") as temporary:
            with patch("sys.argv", ["verify_smoke.py", "--target-dir", temporary]):
                with self.assertRaisesRegex(ValueError, "build the smoke binaries"):
                    smoke.main()


if __name__ == "__main__":
    unittest.main()
