#!/usr/bin/env python3
"""Per-supervisor lease end to end: two bots on two machines, their chat tokens, opening one from
the other's machine, memory sync inside a bot's group, and what happens when machines go away.

    python3 scripts/qa/per-supervisor-lease/run.py --config scripts/qa/per-supervisor-lease/one-linux.json \\
        --log <file> [--set hosts.linux.bin.cli=/path/ferryx-cli]... [--only step,step] [--keep]

The config names the hosts (over ssh, or this computer), the binaries on each of them and which
host plays which machine:

    a  home group, hosts the bot `default`          c  home group, hosts no bot
    b  work group, hosts the bot `work`             d  syncs with no group at first, joins home late
    w  optional: a Windows machine of the home group with core.autocrlf=true

one-linux.json plays all but w on one Linux host. three-hosts.json puts b on this Mac and w on Windows.
{bin_dir} in a path is the host's folder of that name; change any value with --set. A
daemon of a host without namespaces must be built with the feature local-split-qa: the port of its
gateway is fixed otherwise, and the owner's daemon has it.

Exit 0: every step held. 1: a step failed. 3: none failed and some did not run. Nothing of the
hosts' owner is used: see agent.py for the isolation and rig.py for the relay and the account.
"""
import argparse
import base64
import hashlib
import json
import re
import sys
import threading
import time

sys.dont_write_bytecode = True

from rig import EMAIL, Failed, NotRun, Rig, load_config, need  # noqa: E402

KEY = "alpha-" + hashlib.sha256(b"github.com/psl-qa/alpha").hexdigest()[:8]
WORK = "work"
SYNC = 90
# A file that is gone counts as deleted from the second look on.
GONE = 240
# The supervisor's pane session an owner's app messages go to.
PANE_SESSION = "default"
# Bound on one message of the fake harness, from sending it to its settled state.
TURN = 150
SLACK = {"a": ("xapp-psl-home", "xoxb-psl-home"), "b": ("xapp-psl-work", "xoxb-psl-work"), "s": ("xapp-psl-side", "xoxb-psl-side")}
SIDE = "side"
TELEGRAM = "7000000001:AAHpsl-qa-made-up-token-0000000000"


def tag(token):
    return hashlib.sha256(token.encode()).hexdigest()[:12]


def slack_env(rig, who):
    app, bot = SLACK[who]
    return "SLACK_APP_TOKEN=%s\nSLACK_BOT_TOKEN=%s\nFERRYX_HUB_SLACK_API=http://127.0.0.1:%d\nFERRYX_HUB_SLACK_OWNER=UPSLOWNER\nSLACK_HOME_CHANNEL=CPSL%s\n" % (app, bot, rig.chat_port, who.upper())


class Mhc:
    """Notes of an mhc identity: Markdown files in its git repository, committed."""

    name = "mhc"
    root = "home/.omo/memory/agents/%s/repo" % KEY
    folder = root + "/notes"

    def seed(self, machine):
        machine("write", path=self.folder + "/keep-%s-0.md" % machine.name, text=self.body("keep", "kept on %s 0" % machine.name))
        machine.git(self.root, "init", "-q")
        for index in range(1, 4):
            machine.write(self.folder + "/keep-%s-%d.md" % (machine.name, index), self.body("keep", "kept on %s %d" % (machine.name, index)))
        self.commit(machine, "seed")

    def body(self, topic, text):
        return "---\ndescription: %s\n---\n%s\n" % (topic, text)

    def commit(self, machine, message):
        machine.git(self.root, "add", "-A")
        machine.git(self.root, "commit", "-q", "-m", message)

    def put(self, machine, topic, text):
        machine.write("%s/%s.md" % (self.folder, topic), self.body(topic, text))
        self.commit(machine, "note " + topic)

    def drop(self, machine, path):
        machine("remove", path=path)
        self.commit(machine, "forget")

    def forget(self, machine, topic):
        self.drop(machine, "%s/%s.md" % (self.folder, topic))

    def copies(self, machine, topic):
        return machine("glob", pattern="%s/%s*sync-conflict*" % (self.folder, topic))["paths"]


class Claude(Mhc):
    """Topics of Claude Code's auto memory and their lines in its index."""

    name = "claude_code"

    def __init__(self, machine):
        checkout = machine.dir + "/home/code/alpha"
        self.checkout = checkout
        self.root = "home/.claude/projects/" + re.sub(r"[^A-Za-z0-9-]", "-", checkout)
        self.folder = self.root + "/memory"

    def seed(self, machine):
        machine.write(self.root + "/00000000-0000-4000-8000-000000000001.jsonl", json.dumps({"type": "user", "cwd": self.checkout, "sessionId": "00000000-0000-4000-8000-000000000001"}) + "\n")
        for index in range(4):
            self.put(machine, "keep-%s-%d" % (machine.name, index), "kept on %s %d" % (machine.name, index))

    def body(self, topic, text):
        return "---\nname: %s\ndescription: %s\nmetadata:\n  type: project\n---\n%s\n" % (topic, topic, text)

    def index(self, machine):
        return machine.read(self.folder + "/MEMORY.md") or ""

    def put(self, machine, topic, text):
        machine.write("%s/%s.md" % (self.folder, topic), self.body(topic, text))
        index = self.index(machine)
        if "(%s.md)" % topic not in index:
            machine.write(self.folder + "/MEMORY.md", index + "- [%s](%s.md) - %s\n" % (topic, topic, topic))

    def drop(self, machine, path):
        machine("remove", path=path)

    def forget(self, machine, topic):
        kept = [line for line in self.index(machine).splitlines() if "(%s.md)" % topic not in line]
        machine.write(self.folder + "/MEMORY.md", "\n".join(kept) + "\n")
        self.drop(machine, "%s/%s.md" % (self.folder, topic))


class Codex(Mhc):
    """Codex's ad-hoc notes: a peer's memory arrives as a note of its own name."""

    name = "codex"
    root = "home/.codex/memories"
    folder = root + "/extensions/ad_hoc/notes"

    def seed(self, machine):
        machine.write(self.root + "/MEMORY.md", "# Memory\n")
        for index in range(4):
            self.put(machine, "keep-%s-%d" % (machine.name, index), "kept on %s %d" % (machine.name, index))

    def body(self, topic, text):
        return text + "\n"

    def put(self, machine, topic, text):
        machine.write("%s/2026-12-23T00-00-00-%s.md" % (self.folder, topic), self.body(topic, text))

    def forget(self, machine, topic):
        machine("remove", path="%s/2026-12-23T00-00-00-%s.md" % (self.folder, topic))

    def commit(self, machine, message):
        pass


def harnesses(machine):
    return {"mhc": Mhc(), "claude_code": Claude(machine), "codex": Codex()}


def arrives(rig, machine, harness, text, what, timeout=SYNC):
    done = machine.wait(harness.folder + "/*.md", text, timeout)
    rig.measured("%s on %s" % (what, machine.name), "%s after %s s%s" % ("there" if done["ok"] else "NOT there", done["seconds"], " in " + done["path"].rsplit("/", 1)[1] if done["path"] else ""))
    need(done["ok"], "%s did not arrive on %s within %d s; its sync says %s" % (what, machine.name, timeout, sync_line(machine)))
    return done["path"]


def leaves(rig, machine, harness, text, what, timeout=GONE):
    done = machine.wait(harness.folder + "/*.md", text, timeout, absent=True)
    rig.measured("%s on %s" % (what, machine.name), "%s after %s s" % ("gone" if done["ok"] else "STILL there", done["seconds"]))
    need(done["ok"], "%s is still on %s after %d s (%s); its sync says %s" % (what, machine.name, timeout, done["path"], sync_line(machine)))


def sync_line(machine):
    memory = machine.memory()
    status = memory.get("status") or {}
    return json.dumps({"harnesses": [one for one in status.get("harnesses", []) if one.get("enabled") or one["harness"] in ("mhc", "claude_code", "codex")], "holderOffline": status.get("holderOffline"), "storeError": status.get("storeError"), "peers": memory.get("peers"), "agentMemory": memory.get("agentMemory")})[:1400]


def syncing(machine):
    """The harnesses whose memory this machine's hub says it syncs."""
    status = (machine.memory().get("status") or {}).get("harnesses", [])
    return {one["harness"] for one in status if one["enabled"] and one["identities"]}


def three_sync(rig, machine):
    try:
        rig.until("three harnesses sync on %s" % machine.name, lambda: syncing(machine) >= {"mhc", "claude_code", "codex"}, 90)
    except Failed as late:
        raise Failed("%s; %s" % (late, sync_line(machine)))


def conflicts(machine, harness):
    return sum(one["conflicts"] for one in machine.memory().get("agentMemory", []) if one["harness"] == harness.name)


def role(machine):
    hub = (machine.snapshot().get("snapshot") or {}).get("hub") or {}
    return hub.get("role"), hub.get("running")


def projects(snapshot):
    snapshot = snapshot.get("result") or snapshot
    return [one["name"] for one in ((snapshot.get("snapshot") or {}).get("supervisor") or {}).get("projects", [])]


def setup_project(machine, name, checkout="alpha"):
    machine.git("home", "init", "-q", "code/" + checkout)
    return machine.cli("supervisor", "setup", "--owner", "psl", "--project", name, "--repo-identity", "github.com/psl-qa/" + name.lower(), "--host", "local", "--git-common-dir", "%s/home/code/%s/.git" % (machine.dir, checkout), "--json")


def holder(machine, bot):
    held = machine.bot(bot)["holder"]
    return held and held["machineId"]


def slack_ready(machine):
    slack = machine.cli("hub", "status", ok=False).get("slack") or {}
    return slack if slack.get("connected") else None


def forwarded(machine, bot, op, timeout=90):
    """A chat request for a bot that another machine holds."""
    request = {"type": "supervisorChatV1", "op": op, "supervisorId": bot}
    answer = machine.ask({"type": "supervisorBots", "request": {"action": "forward", "supervisorId": bot, "request": request}}, timeout)
    need(answer.get("type") != "error", "%s for %s: %s" % (op["op"], bot, json.dumps(answer)[:600]))
    return answer


def found(value, key):
    """The first value under `key`, however deep the answer wraps it."""
    if isinstance(value, dict):
        if key in value:
            return value[key]
        value = list(value.values())
    for item in value if isinstance(value, list) else []:
        hit = found(item, key)
        if hit is not None:
            return hit
    return None


def direct_message(rig, who, name):
    """The owner sends a bot a message with a file; the number of sockets that heard it."""
    stamp = "%d.000100" % (1798000000 + int(time.time()) % 1000000)
    file = {"id": "F" + name.upper(), "name": name + ".txt", "mimetype": "text/plain", "size": 64, "url_private": "http://127.0.0.1:%d/files/%s.txt" % (rig.chat_port, name)}
    event = {"type": "event_callback", "event_id": "Ev" + name, "team_id": "TPSL", "event": {"type": "message", "subtype": "file_share", "channel": "DPSLOWNER", "channel_type": "im", "user": "UPSLOWNER", "text": "PSLCHAT keep this file", "files": [file], "ts": stamp, "event_ts": stamp}}
    return rig.http("POST", "/_qa/inject", {"token": tag(SLACK[who][0]), "payload": event}, port=rig.chat_port)[1]["sent"]


def move_to_c(rig):
    """The start of a step about giving up. A move that fails is a failure of takeover-killed's
    subject, not of these steps, so it is written down and asked once more."""
    a, c = rig.machine("a"), rig.machine("c")
    if holder(c, "default") != c.id:
        moved = a.cli("supervisor", "bots", "move", "default", "--to", c.id, "--json", ok=False)
        rig.measured("moved to c", moved)
        if moved["_rc"] != 0:
            rig.measured("DEFECT: the move failed; moved to c again", a.cli("supervisor", "bots", "move", "default", "--to", c.id, "--json"))
    rig.until("c holds default and runs it", lambda: holder(c, "default") == c.id and role(c) == ("holder", True), 200)


def takes_back(rig, note):
    """c holds `default`, changes it last, gives it up without its relay; a hosts it and has the change."""
    a, c = rig.machine("a"), rig.machine("c")
    with c.offline():
        setup_project(c, note, note.lower())
        left = c.cli("supervisor", "bots", "unhost", "--json")
        rig.measured("c is told", left)
        need(left["hostedBot"] is None, "c still hosts %s" % left["hostedBot"])
        need((left.get("handover") or {}).get("code") in ("HANDOVER_PENDING", "HANDOVER_FAILED"), "the owner is not told that the relay does not know yet: %s" % left)
    rig.until("the relay learned that c hosts no bot", lambda: c.id not in a.bot("default")["hostedBy"] and holder(a, "default") != c.id, 200)
    rig.measured("a hosts default", a.cli("supervisor", "bots", "host", "default", "--json"))
    rig.until("a holds default and runs it", lambda: holder(a, "default") == a.id and role(a) == ("holder", True), 200)
    rig.measured("projects on a", projects(a.snapshot()))
    need(note in projects(a.snapshot()), "the change c made last is lost: %s" % projects(a.snapshot()))


def steps(rig):
    step = rig.step

    @step("binaries", "the hosts answer and the test binaries are there")
    def _(rig):
        rig.connect_hosts()
        for host in rig.hosts.values():
            files = {name: path for name, path in host.bin.items() if name not in ("ui_dist", "playwright", "chromium")}
            sums = host("sha256", paths=sorted(set(files.values())))
            rig.measured("binaries on %s" % host.name, {name: "%s %s" % (sums[path][:16], path) for name, path in files.items()})
            rig.measured("ferryx on %s" % host.name, host("exec", argv=[host.bin["cli"], "--version"])["out"].strip())
            host("clean", wait=300)
            room = host("room")
            rig.measured("memory of %s" % host.name, room)
            if room["short"]:
                raise NotRun("%s is short of memory, and more load could end the owner's processes: %s" % (host.name, room["short"]))
            host("fresh")
            ports = [rig.relay_port, rig.chat_port]
            for config in rig.config["machines"].values():
                if config["host"] == host.name:
                    ports += [config[port] for port in ("gateway_port", "gate_port", "tracker_port") if port in config]
            taken = host("free-ports", ports=ports)["taken"]
            need(not taken, "ports %s of %s are in use" % (taken, host.name))
        for name in "abcd":
            rig.machine(name)

    @step("baseline", "the owner's daemons and memory are written down first", ["binaries"])
    def _(rig):
        for host in rig.hosts.values():
            rig.facts["baseline " + host.name] = seen = host("baseline", wait=300)
            rig.measured("daemons on %s" % host.name, seen["daemons"])
            rig.measured("memory of the owner on %s" % host.name, "%d mhc stores, %d Claude Code and Codex folders" % (len(seen["memory"]["stores"]), len(seen["memory"]["folders"])))

    @step("relay", "a relay of its own with a new store that knows bots", ["baseline"])
    def _(rig):
        rig.measured("fake chat server", rig.start_chat())
        rig.measured("relay", rig.start_relay())
        rig.open_tunnels()
        rig.until("relay healthy", rig.healthy, 30)

    @step("enroll", "every machine signs in once and keeps its session", ["relay"])
    def _(rig):
        for machine in rig.machines.values():
            made = machine("prepare")
            machine.dir = made["dir"]
            limit = 103 if machine.host.config.get("os") == "darwin" else 107
            need(machine.host.windows or max(made["sockets"]) <= limit, "the root of %s is too long for its sockets: %s" % (machine.name, made["sockets"]))
            rig.sign_in(machine)
            saved = machine("glob", pattern="account/**")["paths"] + machine("glob", pattern="data/**/*account*")["paths"]
            rig.measured("%s keeps" % machine.name, saved)
            need(any(path.endswith("account-session.json") for path in saved), "%s kept no session after its sign-in" % machine.name)
        tables = rig.relay_host("sql", path="relay/account/account-store.sqlite3", query="select name from sqlite_master where name like 'supervisor%' order by name")["rows"]
        rig.measured("supervisor tables of the relay", [row[0] for row in tables])
        need(["supervisor_hosting"] in tables, "the relay's store has no supervisor_hosting")

    @step("start", "the daemons start with made-up agent homes and no session in their environment", ["enroll"])
    def _(rig):
        for name, machine in rig.machines.items():
            machine.git("home", "init", "-q", "code/alpha")
            machine.git("home/code/alpha", "remote", "add", "origin", "https://github.com/psl-qa/alpha.git")
            for harness in harnesses(machine).values():
                harness.seed(machine)
            if name in "ab":
                home = "home/.ferryx/hub/env" if name == "a" else "home/.ferryx/hubs/%s/env" % WORK
                machine.write(home, slack_env(rig, name), private=True)
            if name != "a":
                # What `bots unhost` and `sync-group none` leave behind.
                machine.write("home/.ferryx/supervisors.json", json.dumps({"hostedBot": None, "memorySyncGroup": None}))
        for machine in rig.machines.values():
            machine.start()
            listed, _ = rig.until("%s has its relay" % machine.name, lambda: (lambda bots: None if bots.get("registryError") else bots)(machine.bots()), 60)
            machine.id = listed["machineId"]
            rig.measured("%s is" % machine.name, {"machineId": machine.id, "hostedBot": listed["hostedBot"], "memorySyncGroup": listed["memorySyncGroup"]})
            names = machine("environ")["names"]
            need(names is None or not [one for one in names if "TOKEN" in one], "a token is in the environment of %s" % machine.name)
        need(len({machine.id for machine in rig.machines.values()}) == len(rig.machines), "two machines have one identity")

    @step("host", "`default` runs on a and `work` runs on b, at the same time", ["start"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")
        a.cli("hub", "start")
        made = a.cli("supervisor", "bots", "create", WORK, "--json")
        need(made["bot"]["supervisorId"] == WORK, "the new bot is %s" % made["bot"])
        rig.measured("b hosts work", b.cli("supervisor", "bots", "host", WORK, "--json"))
        for machine, bot in ((a, "default"), (b, WORK)):
            rig.until("%s holds %s and its hub runs" % (machine.name, bot), lambda: holder(machine, bot) == machine.id and role(machine) == ("holder", True), 60)
        need(role(a) == ("holder", True), "a gave up: %s" % (role(a),))
        rig.measured("bots as a lists them", a.bots()["bots"])
        setup_project(a, "PSLHOME")
        setup_project(b, "PSLWORK")

    @step("chat", "each bot connects with its own Slack token and hears only its own chat", ["host"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")
        for machine in (a, b):
            rig.until("Slack of %s" % machine.name, lambda: slack_ready(machine), 60)
        event = {"type": "event_callback", "event_id": "EvPSL", "team_id": "TPSL", "event": {"type": "message", "channel": "CPSLB", "channel_type": "channel", "user": "USTRANGER", "text": "PSLCHAT hello", "ts": "1798000000.000100", "event_ts": "1798000000.000100"}}
        _, sent = rig.http("POST", "/_qa/inject", {"token": tag(SLACK["b"][0]), "payload": event}, port=rig.chat_port)
        need(sent["sent"] == 1, "work has %s sockets" % sent["sent"])
        acks = lambda: [line["token"] for line in rig.chat_log() if line["kind"] == "socket-ack" and line["body"].get("envelope_id") == sent["envelope_id"]]
        rig.until("the event is acknowledged", acks, 30)
        need(acks() == [tag(SLACK["b"][0])], "acknowledged by %s" % acks())
        used = {line["token"] for line in rig.chat_log() if line["kind"] == "slack"}
        need(used == {tag(token) for who in "ab" for token in SLACK[who]}, "tokens used: %s" % used)

    @step("token-telegram", "a Telegram token of one bot is refused for the other", ["host"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")
        a.cli("hub", "telegram", "set-token", stdin=TELEGRAM)
        refused = b.cli("hub", "telegram", "set-token", stdin=TELEGRAM, ok=False)
        rig.measured("b is told", refused["_err"])
        need(refused["_rc"] != 0 and "CHAT_TOKEN_IN_USE" in refused["_err"], "the reuse was not refused: %s" % refused)
        need(not b("glob", pattern="home/.ferryx/hubs/%s/secrets/telegram*" % WORK)["paths"], "the refused token was stored")
        a.cli("hub", "telegram", "set-owner", "1000")
        a.cli("hub", "stop")
        a.cli("hub", "start")
        tried = lambda: [line for line in rig.chat_log() if line["kind"] == "connect" and line["host"].startswith("api.telegram.org")]
        rig.until("the connector tries Telegram and is held at the test network", tried, 60)

    @step("token-slack", "a Slack token of one bot stays off on the other", ["chat"])
    def _(rig):
        b = rig.machine("b")
        opened = lambda who: len([line for line in rig.chat_log() if line["kind"] == "socket-open" and line["token"] == tag(SLACK[who][0])])
        before = opened("a")
        b.stop()
        b.write("home/.ferryx/hubs/%s/env" % WORK, slack_env(rig, "a"), private=True)
        b.start()
        try:
            def refused():
                status = json.dumps(b.cli("hub", "status", ok=False))
                return status if "CHAT_TOKEN_IN_USE" in status else None

            said, _ = rig.until("b says the token is in use", refused, 90)
            at = said.index("CHAT_TOKEN_IN_USE")
            rig.measured("hub status of b", said[max(0, at - 60) : at + 240])
            need(opened("a") == before, "b opened a socket with the token of default")
        finally:
            b.stop()
            b.write("home/.ferryx/hubs/%s/env" % WORK, slack_env(rig, "b"), private=True)
            b.start()
        rig.until("Slack of b with its own token again", lambda: slack_ready(b), 90)

    @step("open-cli", "`work` is opened from a with --bot work and answered by b", ["host"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")

        def seen():
            answer = a.snapshot(WORK)
            return answer if "PSLWORK" in projects(answer) else None

        away, _ = rig.until("a reads work", seen, 60)
        hub = away["result"]["snapshot"]["hub"]
        rig.measured("work as a sees it", {"projects": projects(away), "holder": hub["holderMachineId"], "pairing": hub.get("holderPairing")})
        need(hub["holderMachineId"] == b.id, "answered by %s" % hub["holderMachineId"])
        need(projects(a.snapshot()) == ["PSLHOME"], "the own bot of a shows %s" % projects(a.snapshot()))
        shown = a.cli("supervisor", "goal", "show", "no-such-lane", "--bot", WORK, "--json", ok=False)
        rig.measured("goal show --bot work from a", shown)
        need(shown.get("code") == "NOT_FOUND", "work did not answer the goal command: %s" % shown)
        refused = a.cli("hub", "telegram", "set-token", "--bot", WORK, stdin=TELEGRAM, ok=False)
        rig.measured("a machine-owned command for work on a", refused["_err"] or refused)
        need(refused["_rc"] != 0, "a took a command only b may take")
        engine = a.cli("supervisor", "engine", "status", "--bot", WORK, "--json", ok=False)
        rig.measured("engine status --bot work from a", engine)
        need(engine.get("ok") or engine.get("code") not in ("SUPERVISOR_NOT_HOSTED", "SUPERVISOR_HOLDER_UNREACHABLE"), "the engine of work was not reached: %s" % engine)

    @step("work-home", "the hub of `work` finds the home directory as the hub of `default` does", ["host"])
    def _(rig):
        found = {name: rig.machine(name)("log", pattern="neither HOME nor USERPROFILE|HOME is not set", last=3)["lines"] for name in "ab"}
        rig.measured("complaints about the home directory", found)
        need(not any(found.values()), "a hub does not know its home: %s" % json.dumps(found)[:600])

    @step("lease-warning", "no supervisor claims that a machine of this very build cannot share the lease", ["host"])
    def _(rig):
        found = {name: ((rig.machine(name).snapshot().get("snapshot") or {}).get("hub") or {}).get("machinesWithoutLease") for name in "ab"}
        rig.measured("machinesWithoutLease", found)
        need(not any(found.values()), "all machines run one build that has the lease, yet the owner is told to update: %s" % json.dumps(found))

    @step("switch", "agent control opens by itself on the machines that hold a bot, without the owner", ["open-cli"])
    def _(rig):
        switched = lambda: {name: one.ask({"type": "agentControlSettingsGet"})["settings"]["enabled"] for name, one in rig.machines.items()}
        try:
            # Signing in is the consent; the first machine that pairs opens it.
            rig.until("agent control is on where a bot runs", lambda: (lambda on: on["a"] and on["b"])(switched()), 90)
        finally:
            rig.measured("agent control, untouched by the owner", switched())

    @step("open-web", "the web client opens `default` and `work` at desktop and phone width", ["open-cli"])
    def _(rig):
        browse(rig, "live", {"default": "Runs on", WORK: "Runs on"})

    @step("sync-ready", "mhc, Claude Code and Codex sync on every home machine", ["host"])
    def _(rig):
        rig.machine("c").cli("supervisor", "bots", "sync-group", "default", "--json")
        rig.measured("what c, which hosts no bot, tells of its sync", {"group": rig.machine("c").bots()["memorySyncGroup"], "snapshot": rig.machine("c").snapshot().get("message", "answered")})
        # Only the hub of a bot reports its sync; of c the arriving notes are the proof.
        a, c = rig.machine("a"), rig.machine("c")
        three_sync(rig, a)
        for harness in harnesses(c).values():
            arrives(rig, c, harness, "kept on a 0", "%s: what a had before" % harness.name, 120)
        for harness in harnesses(a).values():
            arrives(rig, a, harness, "kept on c 0", "%s: what c had before" % harness.name, 120)

    @step("work-sync", "mhc, Claude Code and Codex sync on the machine of `work` too", ["host"])
    def _(rig):
        b = rig.machine("b")
        three_sync(rig, b)
        # A status can be of before the bot was chosen; a note that is taken in proves it.
        stored = lambda: {one["harness"]: one["memories"] for one in b.memory().get("agentMemory", [])}
        before = stored()
        for name, harness in harnesses(b).items():
            harness.put(b, "work-only", "PSLWORK note taken in by %s" % name)
        try:
            rig.until("work took one more note of each", lambda: all(stored().get(name, 0) > before.get(name, 0) for name in harnesses(b)), SYNC, every=3)
        except Failed as late:
            raise Failed("%s; before %s, now %s; %s" % (late, before, stored(), sync_line(b)))

    @step("notes", "a note of a reaches c, a note of c reaches a, and none reaches work", ["sync-ready"])
    def _(rig):
        for source, target in (("a", "c"), ("c", "a")):
            one, other = rig.machine(source), rig.machine(target)
            for name, harness in harnesses(one).items():
                harness.put(one, "from-%s" % source, "PSLHOME note of %s in %s" % (source, name))
            for name in harnesses(one):
                arrives(rig, other, harnesses(other)[name], "PSLHOME note of %s in %s" % (source, name), "%s: note of %s" % (name, source))
        b = rig.machine("b")
        for name, harness in harnesses(b).items():
            harness.put(b, "from-b", "PSLWORK note of b in %s" % name)

        def stored():
            return {one["harness"]: one["memories"] for one in b.memory().get("agentMemory", [])}

        rig.until("work took its own notes into its own store", lambda: all(stored().get(name, 0) >= 5 for name in syncing(b)), 120)
        rig.measured("memories of work", stored())
        for source in "ac":
            need(not b("marker", marker="PSLHOME note")["files"], "a home note is on b")
            need(not rig.machine(source)("marker", marker="PSLWORK note")["files"], "a work note is on %s" % source)

    @step("fact", "a fact told on a is recalled on c, and forgotten there when a forgets it", ["sync-ready"])
    def _(rig):
        a, b, c = (rig.machine(name) for name in "abc")
        fact = "PSLHOME fact: the owner keeps the spare key under the third stone"
        told = a.mhc("memory", "remember", fact, cwd="home/code/alpha")
        recall = lambda machine: machine.mhc("memory", "search", "where is the spare key", cwd="home/code/alpha")
        try:
            rig.until("c recalls the fact", lambda: fact in recall(c), SYNC, every=3)
        except Failed as late:
            raise Failed("%s; a said %r; %s" % (late, told.strip(), sync_line(c)))
        need(fact not in recall(b) and not b("marker", marker="PSLHOME fact")["files"], "the fact reached work")
        a.mhc("memory", "forget", told.split("memory ")[1].split()[0], cwd="home/code/alpha")
        rig.until("c no longer recalls it", lambda: fact not in recall(c), SYNC, every=3)
        need(fact not in recall(a), "a still recalls it")

    @step("none", "a machine of no group stays by itself", ["notes"])
    def _(rig):
        d = rig.machine("d")
        listed = d.bots()
        need(listed["hostedBot"] is None and listed["memorySyncGroup"] is None, "d belongs to %s" % listed["memorySyncGroup"])
        for name, harness in harnesses(d).items():
            harness.put(d, "only-d", "PSLNONE note of d in %s" % name)
        found = {"home on d": d("marker", marker="PSLHOME note")["files"], "work on d": d("marker", marker="PSLWORK note")["files"]}
        found.update({"d on " + other: rig.machine(other)("marker", marker="PSLNONE")["files"] for other in "abc"})
        rig.measured("what crossed", found)
        need(not any(found.values()), "notes crossed: %s" % found)

    @step("delete", "a deletion on a reaches c and stays", ["notes"])
    def _(rig):
        a, c = rig.machine("a"), rig.machine("c")
        for name, harness in harnesses(a).items():
            harness.forget(a, "from-a")
        for name in harnesses(a):
            leaves(rig, c, harnesses(c)[name], "PSLHOME note of a in %s" % name, "%s: the deleted note" % name)
        # An exchange that went through after the deletion is what would bring it back.
        for name, harness in harnesses(c).items():
            harness.put(c, "after-delete", "PSLHOME after the deletion in %s" % name)
            arrives(rig, a, harnesses(a)[name], "PSLHOME after the deletion in %s" % name, "%s: a later note" % name)
            for machine in (a, c):
                back = machine.wait(harnesses(machine)[name].folder + "/*.md", "PSLHOME note of a in %s" % name, 0)
                need(not back["ok"], "%s: the deleted note is back on %s" % (name, machine.name))

    @step("conflict", "one note edited on two machines: copies, a notice, and removing the copy settles it", ["delete"])
    def _(rig):
        a, c = rig.machine("a"), rig.machine("c")
        for name in ("mhc", "claude_code"):
            of_a, of_c = harnesses(a)[name], harnesses(c)[name]
            of_a.put(a, "both", "PSLHOME both start with this")
            arrives(rig, c, of_c, "PSLHOME both start with this", "%s: the note both edit" % name)
            with c.offline() as how:
                of_a.put(a, "both", "PSLHOME both as a wants it")
                of_c.put(c, "both", "PSLHOME both as c wants it")
            rig.measured("%s: both edited while" % name, how)
            settle(rig, name, "both", ("PSLHOME both as a wants it", "PSLHOME both as c wants it"), (a, c))

    @step("late-join", "a machine that joins late gets what lives and nothing that was deleted", ["conflict", "none"])
    def _(rig):
        a, c, d = (rig.machine(name) for name in "acd")
        for name, harness in harnesses(a).items():
            harness.put(a, "shared", "PSLHOME the same text on both before they met")
            harness.put(a, "racing", "PSLHOME deleted while a peer first meets us")
            arrives(rig, c, harnesses(c)[name], "PSLHOME the same text on both", "%s: shared" % name)
            arrives(rig, c, harnesses(c)[name], "PSLHOME deleted while a peer", "%s: racing" % name)
            harnesses(d)[name].put(d, "shared", "PSLHOME the same text on both before they met")
            if name != "codex":
                harness.put(a, "differs", "PSLHOME differs as two machines had it")
                arrives(rig, c, harnesses(c)[name], "PSLHOME differs as two", "%s: differs" % name)
                harnesses(d)[name].put(d, "differs", "PSLHOME differs as d alone had it")
                harnesses(d)[name].put(d, "racing", "PSLHOME deleted while a peer first meets us")
        d.cli("supervisor", "bots", "sync-group", "default", "--json")
        for harness in harnesses(a).values():
            harness.forget(a, "racing")
        for name in harnesses(d):
            arrives(rig, d, harnesses(d)[name], "PSLHOME after the deletion in %s" % name, "%s: a living note" % name, 150)
            for machine in (a, c, d):
                back = machine.wait(harnesses(machine)[name].folder + "/*.md", "PSLHOME note of a in %s" % name, 0)
                need(not back["ok"], "%s: a note deleted before d joined is back on %s" % (name, machine.name))

    @step("first-exchange-delete", "a deletion made during a first exchange holds, at the latest when repeated", ["late-join"])
    def _(rig):
        a, c, d = (rig.machine(name) for name in "acd")
        text = "PSLHOME deleted while a peer first meets us"
        for name, harness in harnesses(a).items():
            settled_everywhere(rig, name, (a, c, d))
            back = {machine.name: machine.wait(harnesses(machine)[name].folder + "/*.md", text, 0)["path"] for machine in (a, c, d)}
            rig.measured("%s: after the first deletion" % name, back)
            if back["a"]:
                a("remove", path=back["a"]) if name == "codex" else harness.forget(a, "racing")
            elif back["d"]:
                harnesses(d)[name].forget(d, "racing")
            for machine in (a, c, d):
                leaves(rig, machine, harnesses(machine)[name], text, "%s: the note, after deleting it %s" % (name, "again" if back["a"] or back["d"] else "once"))
            settled_everywhere(rig, name, (a, c, d))
            for machine in (a, c, d):
                need(not machine.wait(harnesses(machine)[name].folder + "/*.md", text, 0)["ok"], "%s: it came back on %s after the second deletion" % (name, machine.name))

    @step("same-text-delete", "a text two machines had before they met is deleted by the one that wrote it first", ["late-join"])
    def _(rig):
        a, c, d = (rig.machine(name) for name in "acd")
        text = "PSLHOME the same text on both"
        for name, harness in harnesses(a).items():
            harness.forget(a, "shared")
            if name == "codex":
                # Every Codex note belongs to the machine that wrote it: d keeps its own, and c shows
                # one of the two until both are deleted.
                settled_everywhere(rig, name, (a, c, d))
                kept = {machine.name: machine.wait(harnesses(machine)[name].folder + "/*.md", text, 0)["path"] for machine in (a, c, d)}
                rig.measured("codex: after a deleted its note", kept)
                need(kept["d"], "codex: the own note of d is gone")
                harnesses(d)[name].forget(d, "shared")
            leaves(rig, c, harnesses(c)[name], text, "%s: the shared text" % name)
            leaves(rig, d, harnesses(d)[name], text, "%s: the shared text" % name)
            settled_everywhere(rig, name, (a, c, d))
            need(not a.wait(harness.folder + "/*.md", text, 0)["ok"], "%s: it came back on a" % name)

    @step("late-conflict", "a text two machines had and another on the third: what the owner sees, and that it settles", ["late-join"])
    def _(rig):
        a, c, d = (rig.machine(name) for name in "acd")
        for name in ("mhc", "claude_code"):
            settle(rig, name, "differs", ("PSLHOME differs as two machines had it", "PSLHOME differs as d alone had it"), (a, c, d))

    @step("windows", "the same notes with core.autocrlf=true on Windows", ["notes"])
    def _(rig):
        w, a = rig.machine("w"), rig.machine("a")
        w.cli("supervisor", "bots", "sync-group", "default", "--json")
        for name, harness in harnesses(a).items():
            harness.put(a, "to-windows", "PSLHOME to Windows in %s" % name)
            arrives(rig, w, harnesses(w)[name], "PSLHOME to Windows in %s" % name, "%s: note of a" % name, 150)
            harnesses(w)[name].put(w, "from-windows", "PSLHOME line one\nPSLHOME from Windows in %s" % name)
            path = arrives(rig, a, harness, "PSLHOME from Windows in %s" % name, "%s: note of w" % name)
            need("\r" not in a.read(path), "%s: line endings of Windows reached a" % name)
            need(not a("glob", pattern=harness.folder + "/*sync-conflict*")["paths"], "%s: line endings made a conflict" % name)

    @step("work-down", "with b killed, `work` is unreachable and `default` goes on", ["open-cli", "chat"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")
        b.stop(kill=True)
        try:
            def refused():
                answer = a.ask({"type": "supervisorBots", "request": {"action": "forward", "supervisorId": WORK, "request": {"type": "supervisorSnapshot", "supervisorId": WORK}}})
                # Until its lease runs out, the last read of work is answered with the error beside it.
                view = ((((answer.get("result") or {}).get("snapshot") or {}).get("hub") or {}).get("holderView") or {}).get("error")
                return answer if answer["type"] == "error" else view

            said, _ = rig.until("a is told that work is not reachable", refused, 200)
            rig.measured("answer", said)
            shown = a.cli("supervisor", "goal", "show", "no-such-lane", "--bot", WORK, "--json", ok=False)
            rig.measured("goal show --bot work", shown)
            need(shown["_rc"] != 0 and shown.get("code") != "NOT_FOUND", "work still answers")
            need(role(a) == ("holder", True), "default stopped too: %s" % (role(a),))
            need(slack_ready(a), "the chat of default stopped too")
            setup_project(a, "PSLALONE", "alone")
            rig.until("the lease of work ran out", lambda: holder(a, WORK) is None, 200)
            rig.measured("work as a lists it", a.bot(WORK))
            browse(rig, "work-down", {"default": "Runs on", WORK: "not running"})
        finally:
            b.start()
        rig.until("work is back on b", lambda: holder(a, WORK) == b.id and role(b) == ("holder", True), 200)
        rig.until("a reads work again", lambda: "PSLWORK" in projects(a.snapshot(WORK)), 90)

    @step("web-first-down", "the web client still opens a running bot when the first computer of its list is off", ["open-web"])
    def _(rig):
        first = browse(rig, "first-up", {"default": "Runs on"})[0]["sidebar"]["sections"][0]["machine"]
        machine = next(one for one in rig.machines.values() if one.id == first)
        rig.measured("the first computer of the side bar", {"machine": machine.name, "all, by id": sorted((one.id, name) for name, one in rig.machines.items())})
        bot, name = (WORK, "b") if machine.name == "a" else ("default", "a")
        chat = web_chat(rig, rig.machine(name), bot)
        failure = []

        def look():
            try:
                browse(rig, "first-down", {bot: "Runs on"}, chat)
            except Exception as error:
                failure.append(error)

        def opened():
            return failure or rig.relay_host("exec", argv=["test", "-f", chat["opened"]], timeout=20)["rc"] == 0

        machine.stop()
        looking = threading.Thread(target=look)
        try:
            looking.start()
            # The phone width runs first, so this covers both.
            rig.until("the browser has the chat open", opened, 500)
        finally:
            machine.start()
            try:
                rig.until("%s is back" % machine.name, lambda: not machine.bots().get("registryError") and all(holder(rig.machine("a"), one) == rig.machine(at).id for one, at in (("default", "a"), (WORK, "b"))), 200)
            finally:
                rig.relay_host("exec", argv=["touch", chat["back"]], timeout=20)
                looking.join()
        if failure:
            raise failure[0]

    @step("bot-switch", "a changes to another bot and back: each uses its own Slack and keeps its own files", ["chat"])
    def _(rig):
        a = rig.machine("a")
        folders = {"default": "home/.ferryx/hub", SIDE: "home/.ferryx/hubs/%s" % SIDE}
        tokens = {"default": "a", SIDE: "s"}
        kept = {}

        def attach(bot, name):
            rig.until("Slack of a as %s" % bot, lambda: slack_ready(a), 90)
            who, other = tokens[bot], tokens[SIDE if bot == "default" else "default"]
            heard = rig.until("one socket of %s" % bot, lambda: direct_message(rig, who, name), 60)[0]
            need(heard == 1, "%s sockets of %s" % (heard, bot))
            need(direct_message(rig, other, name + "-stray") == 0, "the socket of the other bot is still open while a runs %s" % bot)
            done = a.wait(folders[bot] + "/workspace/attachments/slack/**", "/files/%s.txt fetched by" % name, 60)
            everywhere = [path for path in a("marker", marker="/files/%s.txt fetched by" % name)["files"] if "/attachments/" in path]
            rig.measured("file sent to %s" % bot, everywhere)
            need(done["ok"], "%s has no file of its own; it is in %s" % (bot, everywhere))
            need(len(everywhere) == 1, "the file is in %s" % everywhere)
            need(tag(SLACK[who][1]) in a.read(done["path"]), "fetched with another token: %s" % a.read(done["path"]))
            kept[done["path"]] = a.read(done["path"])

        def said(since):
            return {line["token"] for line in rig.chat_log()[since:] if line["kind"] in ("slack", "file")} & {tag(token) for who in tokens.values() for token in SLACK[who]}

        attach("default", "first")
        a.cli("supervisor", "bots", "create", SIDE, "--json")
        a.write(folders[SIDE] + "/env", slack_env(rig, "s"), private=True)
        for bot, name in ((SIDE, "second"), ("default", "third")):
            rig.measured("a hosts %s" % bot, a.cli("supervisor", "bots", "host", bot, "--json"))
            rig.until("a holds %s and runs it" % bot, lambda: holder(a, bot) == a.id and role(a) == ("holder", True), 200)
            rig.until("Slack of a as %s" % bot, lambda: slack_ready(a), 90)
            since = len(rig.chat_log())
            attach(bot, name)
            used = said(since)
            rig.measured("tokens in use as %s" % bot, sorted(used))
            need(used <= {tag(token) for token in SLACK[tokens[bot]]}, "as %s it used a token of the other bot" % bot)
        need("PSLHOME" in projects(a.snapshot()), "default came back without its project: %s" % projects(a.snapshot()))
        for path, held in kept.items():
            need(a.read(path) == held, "%s changed or is gone" % path)

    @step("image-stop", "from a: an image over 100 KB reaches `work` on b, and Stop ends a running reply there", ["open-cli"])
    def _(rig):
        a, b = rig.machine("a"), rig.machine("b")
        log = "home/turns.jsonl"
        image = b"\x89PNG\r\n\x1a\n" + b"".join(hashlib.sha256(b"psl%d" % index).digest() for index in range(9600))
        digest = hashlib.sha256(image).hexdigest()
        attachments = [{"name": "large.png", "mime": "image/png", "data": base64.b64encode(image).decode()}]
        program = {"id": "psl-fake", "name": "PSL fake", "kind": "claude_code", "command": b.host.python, "args": [b.host.beside("fake_harness.py"), b.dir + "/" + log], "defaultModel": "claude-opus-5-5", "enabled": True}
        made = b.ask({"type": "supervisorChatV1", "supervisorId": WORK, "op": {"op": "upsertHarness", "input": program}})
        need(made.get("type") != "error", "the harness was refused: %s" % json.dumps(made)[:600])
        on_b = lambda op: forwarded(a, WORK, op, TURN)
        chose = on_b({"op": "supervisorChoose", "session": PANE_SESSION, "agent": "psl-fake"})
        need(found(chose, "code") is None, "the session did not take the agent: %s" % json.dumps(chose)[:600])
        rig.measured("image", "%d bytes, sha256 %s" % (len(image), digest))
        turns = lambda: [json.loads(line) for line in (b.read(log) or "").splitlines()]

        def send(prompt, request_id, into):
            try:
                into["answer"] = pane_say(rig, on_b, request_id, prompt, attachments)
            except (Failed, NotRun) as error:
                into["answer"] = {"error": str(error)}

        plain = {}
        send("PSLWORK look at this", "psl-image-1", plain)
        rig.measured("the answered turn", json.dumps(plain["answer"])[:900])
        seen = turns()
        need(seen and [(one["size"], one["sha256"]) for one in seen[0]["images"]] == [(len(image), digest)], "b got %s; the turn says %s" % (seen, json.dumps(plain["answer"])[:600]))
        need("PSLREPLY " + digest in json.dumps(plain["answer"]), "the reply did not come back to a")

        held = {}
        turn = threading.Thread(target=send, args=("PSLWORK PSLHOLD never answer", "psl-image-2", held))
        turn.start()
        try:
            running = rig.until("the second reply runs on b", lambda: turns()[1:], 90)[0][0]
            need(running["images"] and running["images"][0]["sha256"] == digest, "the second image is another: %s" % running)
            stopped = pane_request(on_b, "stop", "psl-image-2-stop", {})
            rig.measured("Stop is answered", json.dumps(stopped)[:400])
            need(found(stopped, "requestId") == "psl-image-2", "Stop did not take: %s" % json.dumps(stopped)[:600])
            rig.until("the program of the reply ended on b", lambda: not b("runs", pid=running["pid"])["runs"], 30)
        finally:
            turn.join()
        rig.measured("the stopped turn", json.dumps(held["answer"])[:600])
        need(found(held["answer"], "state") == "cancelled", "the message does not say that it was stopped: %s" % json.dumps(held["answer"])[:900])
        need(not b("glob", pattern="tmp/ferryx-turn-images-*")["paths"], "the images of the turns are left on b")
        later = {}
        send("PSLWORK once more", "psl-image-3", later)
        need("PSLREPLY " + digest in json.dumps(later["answer"]) and len(turns()) == 3, "no reply after a Stop: %s" % json.dumps(later["answer"])[:600])

    @step("takeover-killed", "c is killed while it takes `default` over, and still ends with all of it", ["sync-ready"])
    def _(rig):
        a, c = rig.machine("a"), rig.machine("c")
        killed = {}

        def killer():
            killed.update(c("kill-when", globs=["home/.ferryx/hub/hub.sqlite.incoming*", "home/.ferryx/hub/hub.sqlite.pre-move-*", "home/.ferryx/hub/hub.sqlite.staged*"], timeout=100))

        watcher = threading.Thread(target=killer)
        watcher.start()
        try:
            rig.until("the killer watches c", lambda: c("glob", pattern="tmp/watching")["paths"], 20)
            moved = a.cli("supervisor", "bots", "move", "default", "--to", c.id, "--json", ok=False)
            # Before the join: when the move fails by itself, the killer waits out its 100 s.
            rig.measured("the move answered", moved)
        finally:
            watcher.join()
        rig.measured("c was killed at", killed)
        if not killed.get("killed"):
            need(moved["_rc"] == 0, "the move failed by itself: %s" % moved)
            raise NotRun("the takeover was over before c could be killed")
        rig.measured("hub files of c after the kill", c("glob", pattern="home/.ferryx/hub/hub.sqlite*")["paths"])
        rig.measured("default as a lists it", a.bot("default"))
        c.start()
        rig.until("c holds default and runs it", lambda: holder(c, "default") == c.id and role(c) == ("holder", True), 200)
        need(set(projects(c.snapshot())) >= {"PSLHOME"}, "c lost state: %s" % projects(c.snapshot()))
        need(role(a)[0] != "holder", "a and c both hold default")
        rig.measured("projects on c", projects(c.snapshot()))

    @step("unhost-offline", "c gives `default` up without its relay, and a takes it with the last change", ["sync-ready"])
    def _(rig):
        if not rig.machine("c").cuttable:
            raise NotRun("the host of c cannot cut the network of one machine")
        move_to_c(rig)
        takes_back(rig, "PSLLAST")

    @step("unhost-old-pairing", "the same with pairings made before a pairing named the machine", ["unhost-offline"])
    def _(rig):
        c = rig.machine("c")
        move_to_c(rig)
        c.stop()
        try:
            # What a build of before ee4c9d4c8 left: the devices of c without account_machine_id.
            taken = c("unmark")["marks"]
        finally:
            c.start()
        rig.measured("marks taken from the pairing store of c", taken)
        need(taken, "no pairing of c had a mark, so this is not another case than the step before")
        rig.until("c holds default again", lambda: holder(c, "default") == c.id and role(c) == ("holder", True), 200)
        takes_back(rig, "PSLOLDPAIR")

    @step("crossing", "after all of it nothing of home is on work and nothing of work is at home", ["notes"])
    def _(rig):
        found = {"home on b": rig.machine("b")("marker", marker="PSLHOME")["files"]}
        for name in "acdw":
            if name in rig.machines:
                found["work on " + name] = rig.machine(name)("marker", marker="PSLWORK")["files"]
        rig.measured("found", found)
        need(not any(found.values()), "memory crossed the groups: %s" % found)

    @step("kept", "every machine still has all it had at the start", ["sync-ready"])
    def _(rig):
        for machine in rig.machines.values():
            for name, harness in harnesses(machine).items():
                for index in range(4):
                    have = machine.wait(harness.folder + "/*.md", "kept on %s %d" % (machine.name, index), 0)
                    need(have["ok"], "%s lost its %s note %d" % (machine.name, name, index))


def settled_everywhere(rig, name, machines):
    """An exchange in both directions after now: a new note of the first is on all, and back."""
    first, *others = machines
    mark = "PSLHOME round %d" % time.time_ns()
    harnesses(first)[name].put(first, "round", mark)
    for other in others:
        arrives(rig, other, harnesses(other)[name], mark, "%s: a round" % name)
        answer = mark + " answered by " + other.name
        harnesses(other)[name].put(other, "round-" + other.name, answer)
        arrives(rig, first, harnesses(first)[name], answer, "%s: a round" % name)


def settle(rig, name, topic, texts, machines):
    """Copies and a notice first; then the owner removes the copies and one text is left."""
    own = {machine.name: harnesses(machine)[name] for machine in machines}

    def view():
        seen = {}
        for machine in machines:
            harness = own[machine.name]
            head = machine.read("%s/%s.md" % (harness.folder, topic)) or ""
            copies = harness.copies(machine, topic)
            seen[machine.name] = {"head": next((text for text in texts if text in head), head[-120:]), "copies": {path.rsplit("/", 1)[1]: next((text for text in texts if text in (machine.read(path) or "")), "?") for path in copies}}
        return seen

    def agreed(seen):
        return not any(one["copies"] for one in seen.values()) and len({one["head"] for one in seen.values()}) == 1

    rig.until("%s: a copy beside the note" % name, lambda: any(one["copies"] for one in view().values()), SYNC, every=3)
    settled_everywhere(rig, name, machines)
    seen = view()
    rig.measured("%s: what the owner sees" % name, seen)
    need(all(set(texts) <= {one["head"], *one["copies"].values()} for one in seen.values() if one["copies"]), "%s: a text is lost: %s" % (name, seen))
    counted = {machine.name: conflicts(machine, own[machine.name]) for machine in machines}
    rig.measured("%s: conflicts the snapshot reports" % name, counted)
    need(any(counted.values()), "%s: no notice of the conflict" % name)
    for turn in range(1, 4):
        copies = [(machine, path) for machine in machines for path in own[machine.name].copies(machine, topic)]
        if not copies:
            break
        # As an owner does it: every copy on the first machine that shows one.
        machine = copies[0][0]
        for path in [path for where, path in copies if where is machine]:
            own[machine.name].drop(machine, path)
            rig.measured("%s: removed by hand, turn %d" % (name, turn), "%s on %s" % (path.rsplit("/", 1)[1], machine.name))
        # A removal counts from the second look on (one a minute), and the peers hear of it after that.
        # Removing the copy of another machine before that would settle it twice, differently.
        try:
            rig.until("%s: every machine has one text and no copy" % name, lambda: agreed(view()), GONE, every=5)
            break
        except Failed as late:
            rig.measured("%s: turn %d did not settle it" % (name, turn), str(late))
    settled_everywhere(rig, name, machines)
    seen = view()
    rig.measured("%s: after removing the copies" % name, seen)
    need(agreed(seen), "%s: it is not settled: %s" % (name, seen))
    counted = {machine.name: conflicts(machine, own[machine.name]) for machine in machines}
    need(not any(counted.values()), "%s: conflicts are still reported: %s" % (name, counted))


def pane_request(ask, kind, request_id, params):
    """One pane chat request to the default session through `ask` (an op to its answer); the data of
    its answer, or Failed."""
    answer = ask({"op": "supervisorPane", "session": PANE_SESSION, "request": {"kind": kind, "requestId": request_id, "params": params}})
    need(answer.get("type") != "error", "%s was refused: %s" % (kind, json.dumps(answer)[:600]))
    need(found(answer, "status") == 200 and found(answer, "ok") is True, "%s failed: %s" % (kind, json.dumps(answer)[:600]))
    return found(answer, "data")


def pane_say(rig, ask, request_id, text, attachments=(), timeout=TURN):
    """Sends `text` with `attachments` to the default pane session through `ask` and returns the
    message once it settled: the files are staged first and named in the text, as the app sends
    them."""
    mentions = ""
    for attachment in attachments:
        data = base64.b64decode(attachment["data"])
        staged = pane_request(ask, "fileStage", request_id + "-" + attachment["name"], {"name": attachment["name"], "mediaType": attachment["mime"], "sizeBytes": len(data), "contentBase64": attachment["data"]})
        mention = found(staged, "mentionText")
        need(mention, "the file was not staged: %s" % json.dumps(staged)[:600])
        mentions += mention
    pane_request(ask, "submit", request_id, {"text": mentions + text})
    final = ("finished", "failed", "uncertain", "cancelled")

    def settled():
        listed = ask({"op": "supervisorMessages", "session": PANE_SESSION})
        return next((one for one in found(listed, "messages") or [] if one.get("requestId") == request_id and one.get("state") in final), None)

    return rig.until("message %s settled" % request_id, settled, timeout)[0]


def web_chat(rig, machine, bot):
    """One answered message of `bot`'s default pane session on its holder, for the browser to keep
    open."""
    ask = lambda op: machine.ask({"type": "supervisorChatV1", "supervisorId": bot, "op": op})
    program = {"id": "psl-web", "name": "PSL web", "kind": "claude_code", "command": machine.host.python, "args": [machine.host.beside("fake_harness.py"), machine.dir + "/home/web-turns.jsonl"], "defaultModel": "claude-opus-5-5", "enabled": True}
    made = ask({"op": "upsertHarness", "input": program})
    need(made.get("type") != "error", "the harness was refused: %s" % json.dumps(made)[:600])
    chose = ask({"op": "supervisorChoose", "session": PANE_SESSION, "agent": "psl-web"})
    need(found(chose, "code") is None, "the session did not take the agent: %s" % json.dumps(chose)[:600])
    answer = json.dumps(pane_say(rig, ask, "psl-web-1", "say something"))
    need("PSLREPLY" in answer, "the chat was not answered: %s" % answer[:600])
    chat = {"thread": PANE_SESSION, "says": "PSLREPLY", "opened": rig.relay_host.root + "/chat-opened", "back": rig.relay_host.root + "/first-back"}
    rig.relay_host("exec", argv=["rm", "-f", chat["opened"], chat["back"]], timeout=20)
    return chat


def browse(rig, label, places, chat=None):
    host = rig.relay_host
    for need_ in ("playwright", "chromium", "ui_dist"):
        if need_ not in host.bin:
            raise NotRun("no %s is configured on %s" % (need_, host.name))
    ask = {"playwright": host.bin["playwright"], "chromium": host.bin["chromium"], "client": host.bin["ui_dist"], "email": EMAIL, "mail": host.root + "/relay/account/mail", "origin": rig.origin, "out": host.root, "tag": label, "bots": places, **({"chat": chat} if chat else {})}
    done = host("exec", argv=["bun", host.root + "/browser.ts", json.dumps(ask)], timeout=900, wait=960)
    for line in done["out"].splitlines():
        rig.measured("browser", line)
    rig.measured("screenshots", "%s:%s/%s-*.png" % (host.name, host.root, label))
    need(done["rc"] == 0, "the browser check failed: %s" % (done["err"].strip()[-400:] or "see its lines"))
    return [json.loads(line) for line in done["out"].splitlines()]


def finish(rig):
    """The owner's things once more, then everything this run started ends."""
    for host in rig.hosts.values():
        before = rig.facts.get("baseline " + host.name)
        if before:
            after = host("unharmed", before=before, marker="PSLHOME", wait=600)
            rig.measured("%s after the run" % host.name, after)
            need(not after["lost"] and not after["harm"] and not after["crossed"], "%s: %s" % (host.name, after))
            work = host("unharmed", before=before, marker="PSLWORK", wait=600)
            need(not work["crossed"], "%s: %s" % (host.name, work))


def slow_syncs(rig, machine, millis):
    """Every fsync and rename of the daemon takes longer, as on a busy disk, so saves that may overlap do. Needs strace; it ends with the daemon."""
    pid = json.loads(machine.host("exec", argv=["cat", machine.host.root + "/procs.json"], timeout=20)["out"])[machine.name]["pid"]
    trace = "setsid strace -f -qq -o /dev/null -e trace=fsync,rename -e inject=fsync,rename:delay_enter=%d -p %d >/dev/null 2>&1 &" % (millis * 1000, pid)
    machine.host("exec", argv=["bash", "-c", trace], timeout=20)
    rig.until("the syncs of %s are slowed by %d ms" % (machine.name, millis), lambda: re.search(r"TracerPid:\s+[1-9]", machine.host("exec", argv=["cat", "/proc/%d/status" % pid], timeout=20)["out"]), 20)


def first_moves(args):
    """The first move of `default` to c, each time from new homes and a new relay store."""
    outcomes = []
    unharmed = True
    for turn in range(1, args.first_moves + 1):
        rig = Rig(load_config(args.config, args.set), args.log)
        rig.say("FIRST MOVE %d of %d, %s" % (turn, args.first_moves, " ".join(sys.argv[1:])))
        steps(rig)

        @rig.step("first-move", "a gives `default` to c for the first time", ["sync-ready"])
        def _(rig):
            a, c = rig.machine("a"), rig.machine("c")
            if args.slow_sync:
                slow_syncs(rig, c, args.slow_sync)
            started = time.monotonic()
            moved = a.cli("supervisor", "bots", "move", "default", "--to", c.id, "--json", ok=False)
            rig.measured("the first move answered after %.1f s" % (time.monotonic() - started), moved)
            need(moved["_rc"] == 0, "the first move failed: %s" % moved)
            rig.until("c holds default and runs it", lambda: holder(c, "default") == c.id and role(c) == ("holder", True), 200)

        rig.step("unharmed", "the owner's daemons run on and his memory lost and gained nothing", ["baseline"])(finish)
        try:
            rig.run_steps({"binaries", "baseline", "relay", "enroll", "start", "host", "sync-ready", "first-move", "unharmed"})
        finally:
            rig.clean()
        outcomes.append(" ".join(part for part in (rig.results["first-move"][0], rig.results["first-move"][2]) if part))
        # Anything but PASS: a check that did not run says nothing about the owner's things.
        safety, _, detail = rig.results["unharmed"]
        unharmed = safety == "PASS"
        if not unharmed:
            rig.say("STOPPED after first move %d: unharmed is %s%s" % (turn, safety, ": " + detail if detail else ""))
            break
    for turn, outcome in enumerate(outcomes, 1):
        rig.say("  first move %d: %s" % (turn, outcome))
    passed = sum(outcome == "PASS" for outcome in outcomes)
    rig.say("FIRST MOVES %d of %d held" % (passed, len(outcomes)))
    return 0 if unharmed and passed == len(outcomes) else 1


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", required=True)
    parser.add_argument("--set", action="append", default=[], metavar="KEY=VALUE", help="changes one value of the config, for example hosts.omarchy.bin.cli=/path")
    parser.add_argument("--log", required=True)
    parser.add_argument("--only", help="run these steps only, by name; the others are reported as not run")
    parser.add_argument("--keep", action="store_true", help="leave the machines running for a look; the next run stops them")
    parser.add_argument("--first-moves", type=int, metavar="N", help="only repeats the first move of `default` to c, N times from a fresh start")
    parser.add_argument("--slow-sync", type=int, metavar="MS", help="with --first-moves: every fsync and rename of c takes this much longer")
    args = parser.parse_args()
    if args.first_moves:
        sys.exit(first_moves(args))
    rig = Rig(load_config(args.config, args.set), args.log)
    rig.say("RUN %s of %s" % (rig.run, " ".join(sys.argv[1:])))
    steps(rig)
    rig.step("unharmed", "the owner's daemons run on and his memory lost and gained nothing", ["baseline"])(finish)
    try:
        rig.run_steps(set(args.only.split(",")) if args.only else None)
    finally:
        if args.keep:
            rig.say("the machines are left running (--keep)")
            for tunnel in rig.tunnels:
                tunnel.terminate()
        else:
            rig.clean()
    sys.exit(rig.verdict())


if __name__ == "__main__":
    main()
