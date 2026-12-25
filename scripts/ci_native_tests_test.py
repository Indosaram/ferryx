"""Verify diagnostic staging preserves the complete native suite contract."""
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).with_name('ci-native-tests.sh').resolve()
ROOT = SCRIPT.parent.parent
SPLIT_CRATES = [line.split('#')[0].strip()
                for line in (ROOT / 'crates/split-crates.txt').read_text().splitlines()
                if line.split('#')[0].strip()]
TARGETS = '''backend_hardening daemon_handover_contract daemon_handover_transfer_contract
 daemon_persistence_contract e2e_agent_workflow ghostty_build_contract ghostty_build_info_ffi
 ipc_hardening_contract native_terminal_capability_contract native_terminal_child_surface_contract
 native_terminal_composition_contract native_terminal_engine_contract native_terminal_input_boundary_contract
 native_terminal_surface_host_contract native_terminal_wayland_subsurface_contract platform_build_contract rorca_native_contract
 session_persistence_integration updater_config_contract updater_endpoint_contract worktree_safety'''.split()
# scripts/lib/crate-features.mjs reads each split crate's features from `cargo metadata`. One crate
# with a tests/ directory, so that both suites run it, gets non-default ones.
FEATURE_CRATE = next(manifest for manifest in SPLIT_CRATES
                     if (ROOT / manifest).parent.joinpath('tests').is_dir())
METADATA = {
    'packages': [{'id': manifest, 'manifest_path': str(ROOT / manifest)} for manifest in SPLIT_CRATES],
    'resolve': {'nodes': [{'id': manifest,
                           'features': ['default'] + (['b', 'a'] if manifest == FEATURE_CRATE else [])}
                          for manifest in SPLIT_CRATES]},
}
# Answers `cargo metadata`, and prints the arguments of every other call as one JSON array.
FAKE_CARGO = f'''#!/usr/bin/env python3
import json, sys
print({json.dumps(METADATA)!r} if sys.argv[1] == 'metadata' else json.dumps(sys.argv[1:]))
'''
FAKE_RUSTC = '#!/bin/sh\necho "host: aarch64-apple-darwin"\n'


class NativeSuiteTests(unittest.TestCase):
    def invoke(self, mode, suite):
        with tempfile.TemporaryDirectory() as directory:
            for name, source in (('cargo', FAKE_CARGO), ('rustc', FAKE_RUSTC)):
                tool = Path(directory) / name
                tool.write_text(source)
                tool.chmod(0o755)
            env = dict(os.environ, PATH=directory + os.pathsep + os.environ['PATH'], TEST_SUITE=suite)
            return subprocess.run(['bash', str(SCRIPT), mode], cwd=ROOT, env=env,
                                  capture_output=True, text=True)

    def test_compile_and_run_use_the_original_suite_and_skips(self):
        for suite in ('full', 'integration'):
            with self.subTest(suite=suite):
                expected = ['test', '--manifest-path', 'src-tauri/Cargo.toml', '--target',
                            'aarch64-apple-darwin', '--no-fail-fast']
                if suite == 'full':
                    expected += ['--lib']
                for target in TARGETS:
                    expected += ['--test', target]
                expected += ['--', '--test-threads=1', '--skip', 'native_terminal::renderer::',
                             '--skip', 'terminal::tests::test_spawn_startup_command_omo']
                runs = [expected]
                for manifest in SPLIT_CRATES:
                    features = ['--features', 'a,b'] if manifest == FEATURE_CRATE else []
                    crate = ['test', '--manifest-path', manifest, *features, '--target',
                             'aarch64-apple-darwin', '--no-fail-fast']
                    if suite == 'full':
                        runs.append(crate)
                    elif (ROOT / manifest).parent.joinpath('tests').is_dir():
                        runs.append(crate + ['--test', '*'])
                for mode in ('compile', 'run'):
                    result = self.invoke(mode, suite)
                    self.assertEqual(result.returncode, 0, result.stderr)
                    # The fake cargo prints one JSON array per call; the script also prints notes.
                    calls = [json.loads(line) for line in result.stdout.splitlines()
                             if line.startswith('[')]
                    if mode == 'compile':
                        self.assertEqual([call.pop(1) for call in calls], ['--no-run'] * len(calls))
                    self.assertEqual(calls, runs)

    def test_invalid_mode_or_scope_fails_instead_of_selecting_less_coverage(self):
        self.assertNotEqual(self.invoke('invalid', 'full').returncode, 0)
        self.assertNotEqual(self.invoke('run', 'invalid').returncode, 0)


if __name__ == '__main__':
    unittest.main()
