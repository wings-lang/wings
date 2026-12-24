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
            for filename in ("wings", "wings-runtime", "examples/mvp_runtime"):
                executable = target / "debug" / filename
                executable.parent.mkdir(parents=True, exist_ok=True)
                executable.touch()
            responses = [{"reply": 0}, {"reply": 3}, {"reply": 7}, {"accepted": True},
                         {"accepted": True}, {"reply": 12}, {"reply": None}]
            counter_output = "\n".join(json.dumps(value) for value in responses)
            gc_output = '{"reply":1}\n{"reply":2}\n'
            cursor_output = "\n".join(json.dumps({"reply": value}) for value in (7, 10, 12, 503))
            shrink_responses = [
                {"reply": {"head": {"string": "seed"}, "count": 1}},
                {"reply": {"head": {"string": "seed.6.5.4.3.2.1!0!1!2!3!4!5"}, "count": 7}},
            ]
            shrink_output = "\n".join(json.dumps(value) for value in shrink_responses)
            results = [
                SimpleNamespace(stdout=value)
                for value in ("", counter_output, "", gc_output, gc_output, "", cursor_output, "", '{"reply":27}',
                              "", shrink_output, "", "session passed")
            ]
            with patch("sys.argv", ["verify_smoke.py", "--target-dir", str(target)]), patch.object(
                smoke.aot, "command", side_effect=results
            ) as command, patch.object(smoke, "verify_value_flow") as flow, patch.object(
                smoke, "verify_packed_values"
            ) as packed, patch.object(smoke, "verify_byte_frames") as byte_frames, patch.object(
                smoke, "verify_fault_call_stack"
            ) as fault_stack, patch.object(
                smoke.verify_http, "check_reliability"
            ) as http, patch.object(
                smoke, "verify_module_identities"
            ) as identities, patch.object(smoke, "verify_standard") as standard, patch.object(
                smoke, "verify_request_handles"
            ) as request_handles, patch.object(
                smoke, "verify_keyed_requests"
            ) as keyed_requests, patch.object(
                smoke, "verify_native"
            ) as native, patch.object(
                smoke, "verify_packages"
            ) as packages, patch.object(
                smoke, "verify_executable"
            ) as standalone:
                smoke.main()
            parent = standalone.call_args.args[1]
            for check in (native, identities, http, packed, byte_frames, fault_stack, flow, standard,
                          request_handles, keyed_requests):
                check.assert_called_once_with(target / "debug/wings", target / "debug/wings-runtime", parent)
            for check in (packages, standalone):
                check.assert_called_once_with(target / "debug/wings", parent)
            self.assertEqual(command.call_count, 13)
            self.assertEqual(command.call_args_list[6].args[0][1:3], ["serve", "--trusted"])
            for call, mode in zip(command.call_args_list[3:5], ("run", "serve")):
                self.assertEqual(call.args[0][1], mode)
                self.assertNotIn("--heap-records", call.args[0])
            arguments = command.call_args_list[-1].args[0]
            self.assertEqual(arguments[1], "--trusted")
            self.assertEqual(arguments[-1], target / "debug/wings-runtime")

    def test_package_smoke_uses_only_generated_frozen_inputs(self):
        def invoke(command, *args):
            if command[1] == "init":
                project = command[2]
                (project / "src").mkdir(parents=True)
                (project / "wings.json").write_text('{"entry":"src/main.wings"}')
                (project / "src/lib.wings").write_text("pub fn twice(value: int) -> int => value + value")
            else:
                self.assertEqual(command, ["wings", "run", parent / "frozen", "--frozen"])
                self.assertEqual(len(list((command[2] / "vendor/sha256").glob("*.tar.gz"))), 1)
                return SimpleNamespace(stdout='{"reply":0}')

        with tempfile.TemporaryDirectory() as directory, patch.object(smoke.aot, "command", side_effect=invoke):
            parent = Path(directory)
            with self.assertRaisesRegex(ValueError, "unexpected frozen package reply"):
                smoke.verify_packages("wings", parent)

    def test_smoke_requires_built_executables(self):
        with tempfile.TemporaryDirectory(prefix="wings-smoke-missing-") as temporary:
            with patch("sys.argv", ["verify_smoke.py", "--target-dir", temporary]):
                with self.assertRaisesRegex(ValueError, "build the smoke binaries"):
                    smoke.main()


if __name__ == "__main__":
    unittest.main()
