"""The relay E2E gate fails on ignored, filtered, empty or missing suites; no cargo needed."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest

GATE = Path(__file__).with_name("ci-relay-e2e-gate.py").resolve()
RELAY_MANIFEST = "crates/ferryx-relay/Cargo.toml"
APP_MANIFEST = "src-tauri/Cargo.toml"
FAKE_RELAY_BIN = "/fake/target/aarch64-apple-darwin/debug/ferryx-relay"


def summary(passed=1, failed=0, ignored=0, filtered=0):
    status = "FAILED" if failed else "ok"
    return ("test result: {}. {} passed; {} failed; {} ignored; 0 measured; {} filtered out; "
            "finished in 0.01s").format(status, passed, failed, ignored, filtered)


def artifact_line(name, kind, executable, *, test=False):
    return json.dumps({
        "reason": "compiler-artifact",
        "target": {"name": name, "kind": kind},
        "profile": {"test": test},
        "executable": executable,
    })


def render_suites(suites, *, color=False):
    lines = []
    for name, line in suites:
        running = "\x1b[1m\x1b[92m     Running\x1b[0m" if color else "     Running"
        lines.append("{} tests/{}.rs (target/debug/deps/{}-0)".format(running, name, name))
        lines.append(line)
    return "\n".join(lines)


# The fake cargo is an executable shebang script found on PATH, which only POSIX runs.
@unittest.skipUnless(os.name == "posix", "fake cargo on PATH needs a POSIX shebang script")
class RelayE2EGateTests(unittest.TestCase):
    def run_gate_full(
        self,
        *,
        suites_by_manifest=None,
        exit_codes=None,
        build_exit=0,
        build_lines=None,
        color=False,
        phase=(),
        extra_args=(),
    ):
        """Runs the gate against a fake cargo recording every invocation (argv + FERRYX_RELAY_BIN)."""
        suites_by_manifest = suites_by_manifest or {}
        exit_codes = exit_codes or {}
        if build_lines is None:
            build_lines = [
                artifact_line("ferryx-remote-core", ["lib"], None),
                artifact_line("ferryx-relay", ["lib"], None),
                artifact_line("ferryx-relay", ["bin"], FAKE_RELAY_BIN),
            ]
        outputs = {
            manifest: render_suites(suites, color=color)
            for manifest, suites in suites_by_manifest.items()
        }
        with tempfile.TemporaryDirectory() as directory:
            cargo = Path(directory) / "cargo"
            calls_log = Path(directory) / "calls.jsonl"
            spec = {
                "build_exit": build_exit,
                "build_lines": build_lines,
                "outputs": outputs,
                "exit_codes": exit_codes,
                "calls_log": str(calls_log),
            }
            cargo.write_text(
                "#!{}\n"
                "import json, os, sys\n"
                "spec = {}\n"
                "argv = sys.argv[1:]\n"
                "with open(spec['calls_log'], 'a', encoding='utf-8') as f:\n"
                "    f.write(json.dumps({{'argv': argv, 'relay_bin': os.environ.get('FERRYX_RELAY_BIN')}}) + '\\n')\n"
                "if argv and argv[0] == 'build':\n"
                "    for line in spec['build_lines']:\n"
                "        print(line)\n"
                "    sys.exit(spec['build_exit'])\n"
                "manifest = argv[argv.index('--manifest-path') + 1]\n"
                "out = spec['outputs'].get(manifest, '')\n"
                "if out:\n"
                "    print(out)\n"
                "sys.exit(spec['exit_codes'].get(manifest, 0))\n".format(
                    sys.executable, repr(spec)),
                encoding="utf-8",
            )
            cargo.chmod(0o755)
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"])
            env.pop("FERRYX_RELAY_BIN", None)
            args = [sys.executable, str(GATE), *phase, *extra_args]
            result = subprocess.run(args, env=env, capture_output=True, text=True)
            calls = []
            if calls_log.exists():
                for line in calls_log.read_text(encoding="utf-8").splitlines():
                    calls.append(json.loads(line))
            return result, calls

    def run_gate(self, suites, exit_code=0, *, color=False, phase=()):
        """Single-package convenience helper using --target a --target b."""
        result, _ = self.run_gate_full(
            suites_by_manifest={APP_MANIFEST: suites},
            exit_codes={APP_MANIFEST: exit_code},
            color=color,
            phase=phase,
            extra_args=("--target", "a", "--target", "b"),
        )
        return result

    def default_suites(self, *, relay_summary=None, app_overrides=None):
        app_map = {
            "attach_handshake_hides_sentinel_from_relay": summary(2),
            "relay_pairing_generation_regression": summary(2),
            "relay_two_node": summary(3),
            "relay_node_processes": summary(4),
        }
        if app_overrides:
            for key, value in app_overrides.items():
                if value is None:
                    app_map.pop(key, None)
                else:
                    app_map[key] = value
        relay_list = [] if relay_summary is False else [("relay_node_processes", relay_summary or summary(5))]
        return {
            RELAY_MANIFEST: relay_list,
            APP_MANIFEST: list(app_map.items()),
        }

    def test_default_two_package_flow_builds_relay_propagates_env_and_drops_server_feature(self):
        result, calls = self.run_gate_full(suites_by_manifest=self.default_suites())
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 3)
        self.assertEqual(
            calls[0]["argv"],
            ["build", "--manifest-path", RELAY_MANIFEST, "--bin", "ferryx-relay",
             "--message-format=json-render-diagnostics"],
        )
        self.assertEqual(
            calls[1]["argv"],
            ["test", "--manifest-path", RELAY_MANIFEST, "--no-fail-fast",
             "--test", "relay_node_processes", "--", "--test-threads=1"],
        )
        self.assertEqual(
            calls[2]["argv"],
            ["test", "--manifest-path", APP_MANIFEST, "--no-fail-fast",
             "--test", "integration",
             "--", "--test-threads=1",
             "attach_handshake_hides_sentinel_from_relay::",
             "relay_pairing_generation_regression::",
             "relay_two_node::",
             "relay_node_processes::"],
        )
        self.assertEqual(calls[2]["relay_bin"], FAKE_RELAY_BIN)
        for call in calls:
            self.assertNotIn("--features", call["argv"])
            self.assertNotIn("server", call["argv"])
            self.assertNotIn("--skip", call["argv"])
            self.assertNotIn("--ignored", call["argv"])
        self.assertIn("PASS 5 targets, none ignored or skipped", result.stdout)

    def test_compile_builds_exactly_what_run_runs_across_both_packages(self):
        compiled, compile_calls = self.run_gate_full(phase=["compile"])
        self.assertEqual(compiled.returncode, 0, compiled.stderr)
        ran, run_calls = self.run_gate_full(suites_by_manifest=self.default_suites(), phase=["run"])
        self.assertEqual(ran.returncode, 0, ran.stderr)
        self.assertEqual(len(compile_calls), 3)
        self.assertEqual(len(run_calls), 3)
        self.assertEqual(compile_calls[0]["argv"], run_calls[0]["argv"])
        self.assertEqual(compile_calls[2]["relay_bin"], FAKE_RELAY_BIN)
        for idx in (1, 2):
            compile_argv = compile_calls[idx]["argv"]
            run_argv = run_calls[idx]["argv"]
            self.assertEqual(compile_argv[-1], "--no-run")
            self.assertEqual(compile_argv[:-1], run_argv[:run_argv.index("--")])

    def test_relay_and_app_relay_node_processes_are_verified_independently(self):
        # crates/ferryx-relay fails while src-tauri passes -> must blame crates/ferryx-relay.
        relay_ignored, _ = self.run_gate_full(
            suites_by_manifest=self.default_suites(relay_summary=summary(4, ignored=1)),
        )
        self.assertEqual(relay_ignored.returncode, 1)
        self.assertIn("crates/ferryx-relay:relay_node_processes: 1 ignored", relay_ignored.stderr)
        self.assertNotIn("src-tauri:relay_node_processes:", relay_ignored.stderr)

        # crates/ferryx-relay missing summary while src-tauri passes -> must blame crates/ferryx-relay.
        relay_missing, _ = self.run_gate_full(
            suites_by_manifest=self.default_suites(relay_summary=False),
        )
        self.assertEqual(relay_missing.returncode, 1)
        self.assertIn("crates/ferryx-relay:relay_node_processes: no test summary", relay_missing.stderr)
        self.assertNotIn("src-tauri:relay_node_processes:", relay_missing.stderr)

        # src-tauri fails while crates/ferryx-relay passes -> must blame src-tauri.
        app_failed, _ = self.run_gate_full(
            suites_by_manifest=self.default_suites(app_overrides={"relay_node_processes": summary(3, failed=1)}),
            exit_codes={APP_MANIFEST: 101},
        )
        self.assertEqual(app_failed.returncode, 1)
        self.assertIn("src-tauri:relay_node_processes: 1 failed", app_failed.stderr)
        self.assertNotIn("crates/ferryx-relay:relay_node_processes:", app_failed.stderr)

        # Both packages fail -> both package-qualified problems are reported.
        both_failed, _ = self.run_gate_full(
            suites_by_manifest=self.default_suites(
                relay_summary=summary(0),
                app_overrides={"relay_node_processes": None},
            ),
        )
        self.assertEqual(both_failed.returncode, 1)
        self.assertIn("crates/ferryx-relay:relay_node_processes: zero tests ran", both_failed.stderr)
        self.assertIn("src-tauri:relay_node_processes: no test summary", both_failed.stderr)

    def test_relay_binary_build_failure_stops_before_running_tests(self):
        for phase in ("compile", "run"):
            failed, calls = self.run_gate_full(build_exit=101, phase=[phase])
            self.assertEqual(failed.returncode, 1)
            self.assertEqual(len(calls), 1)
            self.assertIn("cargo build --bin ferryx-relay exited 101", failed.stderr)

            no_exe, calls = self.run_gate_full(
                build_lines=[artifact_line("ferryx-relay", ["lib"], None)],
                phase=[phase],
            )
            self.assertEqual(no_exe.returncode, 1)
            self.assertEqual(len(calls), 1)
            self.assertIn("no executable for ferryx-relay", no_exe.stderr)

    def test_a_failed_compile_fails_the_gate(self):
        result, calls = self.run_gate_full(
            exit_codes={RELAY_MANIFEST: 101},
            phase=["compile"],
        )
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(calls), 2)
        self.assertIn("FAIL compile: crates/ferryx-relay: cargo test --no-run exited 101", result.stderr)

        app_result = self.run_gate([], exit_code=101, phase=["compile"])
        self.assertEqual(app_result.returncode, 1)
        self.assertIn("FAIL compile: src-tauri: cargo test --no-run exited 101", app_result.stderr)

    def test_all_suites_ran_and_nothing_ignored_passes(self):
        result, calls = self.run_gate_full(
            suites_by_manifest={APP_MANIFEST: [("a", summary(3)), ("b", summary(2))]},
            extra_args=("--target", "a", "--target", "b"),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(len(calls), 2)
        argv = calls[1]["argv"]
        self.assertEqual(argv[:6], ["test", "--manifest-path", APP_MANIFEST, "--no-fail-fast", "--test", "integration"])
        self.assertIn("a::", argv)
        self.assertIn("b::", argv)
        self.assertNotIn("--features", argv)
        self.assertNotIn("--skip", argv)
        self.assertNotIn("--ignored", argv)
        self.assertEqual(calls[1]["relay_bin"], FAKE_RELAY_BIN)

    def test_a_running_test_is_named_before_it_ends(self):
        with tempfile.TemporaryDirectory() as directory:
            cargo = Path(directory) / "cargo"
            # Like libtest, names the test without ending the line; it runs until stdin closes.
            cargo.write_text(
                "#!{}\n"
                "import json, sys\n"
                "if sys.argv[1:2] == ['build']:\n"
                "    print({!r})\n"
                "    sys.exit(0)\n"
                "print('test hangs ... ', end='', flush=True)\n"
                "sys.stdin.read()\n".format(
                    sys.executable,
                    artifact_line("ferryx-relay", ["bin"], FAKE_RELAY_BIN),
                ),
                encoding="utf-8",
            )
            cargo.chmod(0o755)
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ["PATH"])
            process = subprocess.Popen([sys.executable, str(GATE), "run", "--target", "a"], env=env,
                                       stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                       stderr=subprocess.DEVNULL)
            # Ends the test itself if the gate holds the name back.
            deadline = threading.Timer(10, process.stdin.close)
            deadline.start()
            try:
                named = process.stdout.read(len(b"test hangs ... "))
                self.assertTrue(deadline.is_alive(), "the gate held the name back")
                self.assertEqual(named, b"test hangs ... ")
            finally:
                deadline.cancel()
                process.stdin.close()
                process.stdout.read()
                process.stdout.close()
                process.wait(timeout=10)

    def test_an_ignored_test_fails_the_gate(self):
        result = self.run_gate([("a", summary(3)), ("b", summary(2, ignored=1))])
        self.assertEqual(result.returncode, 1)
        self.assertIn("b: 1 ignored", result.stderr)

    def test_colored_target_headers_preserve_each_suite_verdict(self):
        passed = self.run_gate([("a", summary(3)), ("b", summary(2))], color=True)
        self.assertEqual(passed.returncode, 0, passed.stderr)
        failed = self.run_gate([("a", summary(1)), ("b", summary(7, failed=1))], exit_code=101, color=True)
        self.assertEqual(failed.returncode, 1)
        self.assertIn("b: 1 failed", failed.stderr)
        self.assertNotIn("no test summary", failed.stderr)

    def test_a_filtered_test_fails_the_gate(self):
        result = self.run_gate([("a", summary(3, filtered=2)), ("b", summary(2))])
        self.assertEqual(result.returncode, 1)
        self.assertIn("a: 2 filtered out", result.stderr)

    def test_a_suite_with_zero_tests_fails_the_gate(self):
        result = self.run_gate([("a", summary(0)), ("b", summary(2))])
        self.assertEqual(result.returncode, 1)
        self.assertIn("a: zero tests ran", result.stderr)

    def test_a_missing_suite_fails_the_gate(self):
        result = self.run_gate([("a", summary(3))])
        self.assertEqual(result.returncode, 1)
        self.assertIn("b: no test summary", result.stderr)

    def test_a_failing_cargo_run_fails_the_gate(self):
        result = self.run_gate([("a", summary(3, failed=1)), ("b", summary(2))], exit_code=101)
        self.assertEqual(result.returncode, 1)
        self.assertIn("cargo test exited 101", result.stderr)
        self.assertIn("a: 1 failed", result.stderr)

    def test_consolidated_integration_output_maps_each_module_summary(self):
        out = (
            "     Running tests/integration.rs (target/debug/deps/integration-0)\n"
            "test a::one ... ok\n"
            "test a::two ... ok\n"
            "test b::one ... FAILED\n"
            + summary(2, failed=1, filtered=99)
        )
        result, _ = self.run_gate_full(
            suites_by_manifest={APP_MANIFEST: [("integration", "test a::one ... ok\ntest b::one ... ok\n" + summary(2, filtered=99))]},
            extra_args=("--target", "a", "--target", "b"),
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        failed, _ = self.run_gate_full(
            suites_by_manifest={APP_MANIFEST: [("integration", "test a::one ... ok\ntest b::one ... FAILED\n" + summary(1, failed=1, filtered=99))]},
            exit_codes={APP_MANIFEST: 101},
            extra_args=("--target", "a", "--target", "b"),
        )
        self.assertEqual(failed.returncode, 1)
        self.assertIn("b: 1 failed", failed.stderr)
        self.assertNotIn("a: ", failed.stderr)


if __name__ == "__main__":
    unittest.main()
