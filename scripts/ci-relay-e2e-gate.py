#!/usr/bin/env python3
"""Run the relay end-to-end suites and refuse any run that did not exercise them fully.

A relay E2E target counts as passed only when cargo exits 0, every named target reports a
libtest summary, at least one test ran in each, and nothing was ignored, filtered or skipped.
An ignored or missing suite is a failure, never a quiet green.

"compile" only builds the same binary and targets, so that CI can bound compiling and running
separately.
"""
import argparse
import codecs
import io
import json
import os
import re
import subprocess
import sys

RELAY_MANIFEST = "crates/ferryx-relay/Cargo.toml"
RELAY_TARGETS = ("relay_node_processes",)
APP_MANIFEST = "src-tauri/Cargo.toml"
APP_TARGETS = (
    "attach_handshake_hides_sentinel_from_relay",
    "relay_pairing_generation_regression",
    "relay_two_node",
    "relay_node_processes",
)
SGR = re.compile(r"\x1b\[[0-9;]*m")
RUNNING = re.compile(r"^\s*Running tests[/\\](?P<name>[A-Za-z0-9_]+)\.rs\b")
TEST_LINE = re.compile(r"^test (?P<suite>[A-Za-z0-9_]+)::\S+ \.\.\. (?P<outcome>ok|FAILED|ignored)")
RESULT = re.compile(
    r"^test result: (?P<status>\w+)\. (?P<passed>\d+) passed; (?P<failed>\d+) failed; "
    r"(?P<ignored>\d+) ignored; (?P<measured>\d+) measured; (?P<filtered>\d+) filtered out"
)


def package_label(manifest):
    return manifest[:-len("/Cargo.toml")] if manifest.endswith("/Cargo.toml") else manifest


def select_suites(targets=None, relay_targets=None):
    if not targets and not relay_targets:
        return (
            (RELAY_MANIFEST, RELAY_TARGETS),
            (APP_MANIFEST, APP_TARGETS),
        )
    suites = []
    if relay_targets:
        suites.append((RELAY_MANIFEST, tuple(relay_targets)))
    if targets:
        suites.append((APP_MANIFEST, tuple(targets)))
    return tuple(suites)


def relay_build_command():
    return [
        "cargo", "build",
        "--manifest-path", RELAY_MANIFEST,
        "--bin", "ferryx-relay",
        "--message-format=json-render-diagnostics",
    ]


def command(manifest, targets, phase):
    args = ["cargo", "test", "--manifest-path", manifest, "--no-fail-fast"]
    if manifest == APP_MANIFEST:
        args += ["--test", "integration"]
        if phase == "compile":
            return args + ["--no-run"]
        return args + ["--", "--test-threads=1"] + [f"{target}::" for target in targets]
    for target in targets:
        args += ["--test", target]
    if phase == "compile":
        return args + ["--no-run"]
    return args + ["--", "--test-threads=1"]


def build_relay_bin():
    """Build ferryx-relay and extract its executable path from cargo's JSON output."""
    process = subprocess.run(
        relay_build_command(),
        stdout=subprocess.PIPE,
        stderr=None,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if process.returncode != 0:
        return None, "cargo build --bin ferryx-relay exited {}".format(process.returncode)
    executable = None
    for line in process.stdout.splitlines():
        line = line.strip()
        if not line.startswith("{"):
            continue
        try:
            message = json.loads(line)
        except ValueError:
            continue
        if not isinstance(message, dict) or message.get("reason") != "compiler-artifact":
            continue
        target = message.get("target") or {}
        profile = message.get("profile") or {}
        if (
            message.get("executable")
            and target.get("name") == "ferryx-relay"
            and "bin" in (target.get("kind") or ())
            and not profile.get("test", False)
        ):
            executable = message["executable"]
    if not executable:
        return None, "cargo build reported no executable for ferryx-relay"
    return executable, None


def env_for(manifest, relay_bin):
    if manifest == APP_MANIFEST:
        return dict(os.environ, FERRYX_RELAY_BIN=relay_bin)
    return None


def summaries(output):
    """Maps each integration target (or consolidated `integration` module) to its libtest summary."""
    found = {}
    current = None
    consolidated_counts = {}
    for line in output.splitlines():
        line = SGR.sub("", line)
        running = RUNNING.match(line)
        if running:
            current = running.group("name")
            if current == "integration":
                consolidated_counts = {}
            continue
        if current == "integration":
            tm = TEST_LINE.match(line)
            if tm:
                suite = tm.group("suite")
                outcome = tm.group("outcome")
                rec = consolidated_counts.setdefault(
                    suite,
                    {"status": "ok", "passed": 0, "failed": 0, "ignored": 0, "measured": 0, "filtered": 0},
                )
                if outcome == "ok":
                    rec["passed"] += 1
                elif outcome == "FAILED":
                    rec["failed"] += 1
                    rec["status"] = "FAILED"
                elif outcome == "ignored":
                    rec["ignored"] += 1
                continue
        result = RESULT.match(line)
        if result and current is not None:
            if current == "integration":
                for suite, rec in consolidated_counts.items():
                    found[suite] = rec
            else:
                found[current] = {key: (value if key == "status" else int(value))
                                  for key, value in result.groupdict().items()}
            current = None
    return found


def verdict(returncode, output, targets, package=None):
    """Every reason this run must not count as a pass; empty means it passed."""
    problems = []
    prefix = "{}:".format(package) if package else ""
    if returncode != 0:
        if package:
            problems.append("{}: cargo test exited {}".format(package, returncode))
        else:
            problems.append("cargo test exited {}".format(returncode))
    found = summaries(output)
    for target in targets:
        name = "{}{}".format(prefix, target)
        summary = found.get(target)
        if summary is None:
            problems.append("{}: no test summary (target missing or not run)".format(name))
            continue
        if summary["status"] != "ok" or summary["failed"]:
            problems.append("{}: {} failed".format(name, summary["failed"]))
        if summary["passed"] == 0:
            problems.append("{}: zero tests ran".format(name))
        if summary["ignored"]:
            problems.append("{}: {} ignored".format(name, summary["ignored"]))
        if summary["filtered"]:
            problems.append("{}: {} filtered out".format(name, summary["filtered"]))
    return problems


def run_cargo_test(manifest, targets, env=None):
    process = subprocess.Popen(
        command(manifest, targets, "run"),
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=env,
    )
    captured = []
    assert process.stdout is not None
    decoder = io.IncrementalNewlineDecoder(
        codecs.getincrementaldecoder("utf-8")("replace"),
        translate=True,
    )
    # Echo what arrives at once, not line by line: libtest names a test before it runs it and ends
    # that line only afterwards, so a hung test is named by the unfinished last line.
    while chunk := os.read(process.stdout.fileno(), 65536):
        text = decoder.decode(chunk)
        sys.stdout.write(text)
        sys.stdout.flush()
        captured.append(text)
    trailing = decoder.decode(b"", final=True)
    if trailing:
        sys.stdout.write(trailing)
        sys.stdout.flush()
        captured.append(trailing)
    returncode = process.wait()
    return returncode, "".join(captured)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("phase", nargs="?", choices=("compile", "run"), default="run")
    parser.add_argument("--target", action="append", dest="targets",
                        help="override the src-tauri relay E2E target list (tests only)")
    parser.add_argument("--relay-target", action="append", dest="relay_targets",
                        help="override the crates/ferryx-relay E2E target list (tests only)")
    args = parser.parse_args(argv)
    suites = select_suites(args.targets, args.relay_targets)
    total_targets = sum(len(targets) for _, targets in suites)

    relay_bin, build_error = build_relay_bin()
    if build_error:
        prefix = "FAIL compile: " if args.phase == "compile" else "FAIL "
        print("relay-e2e-gate: {}{}".format(prefix, build_error), file=sys.stderr)
        return 1

    if args.phase == "compile":
        for manifest, targets in suites:
            returncode = subprocess.call(
                command(manifest, targets, args.phase),
                env=env_for(manifest, relay_bin),
            )
            if returncode != 0:
                print(
                    "relay-e2e-gate: FAIL compile: {}: cargo test --no-run exited {}".format(
                        package_label(manifest), returncode),
                    file=sys.stderr,
                )
                return 1
        print("relay-e2e-gate: compiled {} targets".format(total_targets))
        return 0

    # cargo output is UTF-8; a narrower console encoding (cp949, cp1252) must not crash the echo.
    if isinstance(sys.stdout, io.TextIOWrapper):
        sys.stdout.reconfigure(errors="replace")
    problems = []
    for manifest, targets in suites:
        returncode, output = run_cargo_test(manifest, targets, env=env_for(manifest, relay_bin))
        problems.extend(verdict(returncode, output, targets, package=package_label(manifest)))
    for problem in problems:
        print("relay-e2e-gate: FAIL {}".format(problem), file=sys.stderr)
    if problems:
        return 1
    print("relay-e2e-gate: PASS {} targets, none ignored or skipped".format(total_targets))
    return 0


if __name__ == "__main__":
    sys.exit(main())
