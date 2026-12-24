"""The rig of run.py: hosts, isolated machines, the relay and the step log. Standard library only."""
import http.client
import json
import os
import re
import shlex
import subprocess
import sys
import threading
import time
import urllib.parse
from contextlib import contextmanager
from datetime import datetime, timezone

HERE = os.path.dirname(os.path.abspath(__file__))
EMAIL = "owner@psl.test"
# Between two looks at a remote state. Every wait has a deadline and reports what it measured.
LOOK = 1.0


class Failed(Exception):
    """The product did not do what the step expects."""


class NotRun(Exception):
    """The step could not be tried here; it is reported as not run, never as passed."""


def need(condition, message):
    if not condition:
        raise Failed(message)


class Host:
    """One computer, driven through agent.py: here, or over ssh."""

    def __init__(self, name, config, run):
        self.name, self.config, self.run = name, config, run
        self.root = config["root"]
        self.bin = config["bin"]
        self.python = config.get("python", "python3")
        self.ssh = config.get("ssh")
        self.ssh_options = ["-F", os.path.expanduser(config["ssh_config"])] if "ssh_config" in config else []
        self.windows = config.get("os") == "windows"
        self.control = ["-o", "BatchMode=yes", "-o", "ClearAllForwardings=yes", "-o", "ControlMaster=auto", "-o", "ControlPersist=60", "-o", "ControlPath=~/.ssh/psl-%C"]
        # What an ssh session starts may end with it (logind); a scope of its own does not.
        self.wrap = config.get("wrap", [])
        self.agent = os.path.join(HERE, "agent.py")

    def command(self, argv):
        if not self.ssh:
            return argv
        line = " ".join(argv) if self.windows else " ".join(quote(word) for word in argv)
        return ["ssh", *self.ssh_options, *self.control, self.ssh, line]

    def install(self):
        """Puts agent.py and its companions on the host and turns '~' into the host's home."""
        code = (
            "import json,os,sys;r=json.load(sys.stdin);d=os.path.expanduser(r['root']);os.makedirs(d,exist_ok=True)\n"
            "for n,t in r['files'].items(): open(os.path.join(d,n),'w',encoding='utf-8',newline=chr(10)).write(t)\n"
            "print(json.dumps([os.path.realpath(d)]+[os.path.expanduser(p) for p in r['paths']]))"
        )
        files = {}
        for name in ("agent.py", "fake_chat.py", "fake_harness.py", "gate.c", "browser.ts"):
            with open(os.path.join(HERE, name), encoding="utf-8") as file:
                files[name] = file.read()
        names = sorted(self.bin)
        # Encoded, so that no shell on the way reads the quotes.
        import base64
        wrapped = "import base64;exec(base64.b64decode('%s'))" % base64.b64encode(code.encode()).decode()
        argv = [self.python, "-c", '"%s"' % wrapped if self.windows and self.ssh else wrapped]
        done = subprocess.run(self.command(argv), input=json.dumps({"root": self.root, "files": files, "paths": [self.bin[name] for name in names]}), capture_output=True, text=True, timeout=60)
        if done.returncode != 0:
            raise NotRun("%s cannot be used: %s" % (self.name, done.stderr.strip()[-400:]))
        self.root, *paths = json.loads(done.stdout)
        self.bin = dict(zip(names, paths))
        self.agent = self.root + ("\\" if self.windows else "/") + "agent.py"

    def beside(self, name):
        """The path of a file `install` put on the host."""
        return self.root + "/" + name

    def __call__(self, op, wait=180, **fields):
        request = json.dumps({"op": op, "root": self.root, "run": self.run, **fields})
        done = subprocess.run(self.command([*self.wrap, self.python, self.agent]), input=request, capture_output=True, text=True, timeout=wait)
        try:
            answer = json.loads(done.stdout)
        except ValueError:
            raise NotRun("%s did not answer %s: %s" % (self.name, op, (done.stderr or done.stdout).strip()[-400:]))
        if "error" in answer:
            raise Failed("%s on %s: %s" % (op, self.name, answer["error"]))
        return answer["ok"]


def quote(word):
    # A leading ~ is the remote home.
    return "~/" + shlex.quote(word[2:]) if word.startswith("~/") else shlex.quote(word)


class Machine:
    """One isolated Ferryx machine: a daemon with its own home, data, identity and network."""

    def __init__(self, name, host, config, rig):
        self.name, self.host, self.rig = name, host, rig
        self.id = None
        self.spec = {
            "name": name,
            "run": rig.run,
            "origin": rig.origin,
            "relay_port": rig.relay_port,
            "chat_port": rig.chat_port,
            "tracker_port": config.get("tracker_port", 28950 + ord(name[0]) - ord("a")),
            "gateway_port": config.get("gateway_port"),
            "namespaces": host.config.get("namespaces", False),
            "gate_port": config.get("gate_port"),
            "autocrlf": config.get("autocrlf", False),
            "daemon": host.bin["daemon"],
            "cli": host.bin["cli"],
            "mhc": host.bin["mhc"],
            "read_only": sorted({os.path.dirname(host.bin[name]) for name in ("daemon", "cli", "mhc")}),
        }

    def __call__(self, op, **fields):
        return self.host(op, instance=self.spec, **fields)

    def start(self):
        return self("start", timeout=90)

    def stop(self, kill=False):
        return self("stop", kill=kill)

    def cli(self, *args, stdin="", ok=True, timeout=120):
        """Runs ferryx-cli here. With ok, a failure ends the step; the parsed answer comes back."""
        done = self("cli", args=list(args), stdin=stdin, timeout=timeout, wait=timeout + 60)
        answer = parsed(done["out"])
        answer["_rc"], answer["_err"] = done["rc"], done["err"].strip()[-600:]
        if ok and done["rc"] != 0:
            raise Failed("%s: ferryx-cli %s exited %s: %s" % (self.name, " ".join(args), done["rc"], (done["out"] + done["err"]).strip()[-600:]))
        return answer

    def mhc(self, *args, cwd=None, stdin=""):
        done = self("mhc", args=list(args), cwd=cwd, stdin=stdin)
        need(done["rc"] == 0, "%s: mhc %s exited %s: %s" % (self.name, " ".join(args), done["rc"], (done["out"] + done["err"]).strip()[-600:]))
        return done["out"]

    def git(self, cwd, *args):
        done = self("git", cwd=cwd, args=list(args))
        need(done["rc"] == 0, "%s: git %s: %s" % (self.name, " ".join(args), done["err"].strip()[-400:]))
        return done["out"]

    def bots(self, ok=True):
        return self.cli("supervisor", "bots", "list", "--json", ok=ok)

    def bot(self, bot_id):
        listed = self.bots()
        for bot in listed["bots"]:
            if bot["supervisorId"] == bot_id:
                return bot
        raise Failed("%s does not list bot %s: %s" % (self.name, bot_id, json.dumps(listed)[:600]))

    def ask(self, request, timeout=60):
        return self("ask", request=request, timeout=timeout)

    def snapshot(self, bot=None):
        request = {"type": "supervisorSnapshot"}
        if bot:
            request = {"type": "supervisorBots", "request": {"action": "forward", "supervisorId": bot, "request": {"type": "supervisorSnapshot", "supervisorId": bot}}}
        return self.ask(request)

    def memory(self):
        snapshot = self.snapshot().get("snapshot") or {}
        return (snapshot.get("hub") or {}).get("memorySync") or {}

    def write(self, path, text, **fields):
        self("write", path=path, text=text, **fields)

    def read(self, path):
        return self("read", path=path)["text"]

    def wait(self, pattern, text="", timeout=60, absent=False):
        return self("wait", pattern=pattern, text=text, timeout=timeout, absent=absent, wait=timeout + 60)

    @property
    def cuttable(self):
        return bool(self.spec["namespaces"] or self.spec["gate_port"])

    @contextmanager
    def offline(self):
        """Without its relay: its network cut where that can be done to it alone, else its daemon stopped."""
        if self.cuttable:
            self("network", up=False)
            try:
                yield "network cut"
            finally:
                self("network", up=True)
        else:
            self.stop()
            try:
                yield "daemon stopped"
            finally:
                self.start()


def parsed(out):
    """The JSON an answer holds: all of it, or its last line."""
    for text in (out, out.strip().rsplit("\n", 1)[-1]):
        try:
            value = json.loads(text)
            return value if isinstance(value, dict) else {"value": value}
        except ValueError:
            continue
    return {"text": out.strip()}


class Rig:
    def __init__(self, config, log_path):
        self.config = config
        self.run = config.get("run") or "psl-" + datetime.now(timezone.utc).strftime("%m%d%H%M%S")
        self.relay_port, self.chat_port = config["relay_port"], config["chat_port"]
        self.origin = "http://127.0.0.1:%d" % self.relay_port
        self.log_path = log_path
        os.makedirs(os.path.dirname(os.path.abspath(log_path)), exist_ok=True)
        self.log_file = open(log_path, "a", encoding="utf-8", buffering=1)
        self.lock = threading.Lock()
        self.results = {}
        self.steps = []
        self.hosts, self.machines, self.down, self.facts = {}, {}, {}, {}
        self.tunnels = []
        self.session = None

    # The log

    def say(self, line):
        with self.lock:
            text = "%s %s" % (datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"), line)
            self.log_file.write(text + "\n")
            print(text, flush=True)

    def measured(self, name, value):
        value = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, sort_keys=True)
        self.say("    %s: %s" % (name, value[:1500]))

    def step(self, name, title, needs=()):
        def register(body):
            self.steps.append((name, title, needs, body))
            return body

        return register

    def run_steps(self, only=None):
        for name, title, needs, body in self.steps:
            if only and name not in only:
                self.finish(name, title, "NOT RUN", "left out with --only", 0)
                continue
            missing = [need for need in needs if self.results.get(need, ("NOT RUN",))[0] != "PASS"]
            if missing:
                self.finish(name, title, "NOT RUN", "needs " + ", ".join(missing), 0)
                continue
            self.say("STEP %s: %s" % (name, title))
            started = time.monotonic()
            try:
                body(self)
                outcome, detail = "PASS", ""
            except NotRun as reason:
                outcome, detail = "NOT RUN", str(reason)
            except Failed as reason:
                outcome, detail = "FAIL", str(reason)
            except Exception as error:
                outcome, detail = "FAIL", "harness: %s: %s" % (type(error).__name__, error)
            self.finish(name, title, outcome, detail, time.monotonic() - started)
            if outcome == "FAIL":
                self.collect(name)

    def finish(self, name, title, outcome, detail, seconds):
        self.results[name] = (outcome, title, detail)
        self.say("%-7s %s (%.1f s) %s%s" % (outcome, name, seconds, title, ": " + detail if detail else ""))

    def collect(self, step):
        """The log lines around a failure, from every machine that answers."""
        for machine in self.machines.values():
            try:
                for line in machine("log", pattern=r"WARN|ERROR|panicked", last=12)["lines"]:
                    self.say("    log %s: %s" % (machine.name, re.sub(r"\x1b\[[0-9;]*m", "", line)[:600]))
            except (Failed, NotRun, subprocess.SubprocessError, OSError) as error:
                self.say("    log %s: unreadable: %s" % (machine.name, error))

    # Waiting

    def until(self, what, look, timeout, every=LOOK):
        """The first true answer of `look` and the seconds it took; a Failed with the last one."""
        started = time.monotonic()
        while True:
            last = look()
            spent = time.monotonic() - started
            if last:
                self.measured(what, "after %.1f s" % spent)
                return last, spent
            if spent > timeout:
                raise Failed("%s: not within %d s" % (what, timeout))
            time.sleep(every)

    # Hosts, relay, account

    def connect_hosts(self):
        for name, config in self.config["hosts"].items():
            host = Host(name, config, self.run)
            try:
                host.install()
                self.hosts[name] = host
            except (NotRun, subprocess.SubprocessError, OSError) as error:
                self.down[name] = str(error)
                self.say("    host %s is left out: %s" % (name, error))
        relay = self.config["relay_host"]
        if relay not in self.hosts:
            raise NotRun("the relay host %s is not there" % relay)
        self.relay_host = self.hosts[relay]
        for name, config in self.config["machines"].items():
            if config["host"] in self.hosts:
                self.machines[name] = Machine(name, self.hosts[config["host"]], config, self)

    def machine(self, name):
        if name not in self.machines:
            config = self.config["machines"].get(name)
            raise NotRun("no machine '%s' is configured" % name if not config else "host %s is not there: %s" % (config["host"], self.down.get(config["host"])))
        return self.machines[name]

    def start_relay(self):
        host = self.relay_host
        env = {
            "HOME": host.root + "/relay",
            "FERRYX_DEPLOYMENT_MODE": "selfhost",
            "FERRYX_RELAY_PORT": str(self.relay_port),
            "FERRYX_ACCOUNT_ORIGIN": self.origin,
            "FERRYX_ACCOUNT_RELAY_ORIGIN": self.origin,
            "FERRYX_ACCOUNT_DATA_DIR": host.root + "/relay/account",
            "FERRYX_DATA_DIR": host.root + "/relay/data",
            "FERRYX_RUNTIME_DIR": host.root + "/relay/run",
            "FERRYX_UI_DIST_DIR": host.bin["ui_dist"],
            "RUST_LOG": "info",
        }
        return host("spawn", name="relay", argv=[host.bin["relay"]], env=env, port=self.relay_port, dirs=["relay", "relay/account", "relay/data", "relay/run"])

    def start_chat(self):
        host = self.relay_host
        argv = [host.python, host.root + "/fake_chat.py", str(self.chat_port), host.root + "/chat.jsonl"]
        return host("spawn", name="chat", argv=argv, env={"HOME": host.root}, port=self.chat_port)

    def open_tunnels(self):
        """Gives this computer and every host the relay's and the chat server's loopback ports."""
        ports = (self.relay_port, self.chat_port)
        if self.relay_host.ssh:
            self.tunnel([word for port in ports for word in ("-L", "127.0.0.1:%d:127.0.0.1:%d" % (port, port))], self.relay_host)
        for host in self.hosts.values():
            if host.ssh and host is not self.relay_host:
                self.tunnel([word for port in ports for word in ("-R", "127.0.0.1:%d:127.0.0.1:%d" % (port, port))], host)

    def tunnel(self, forwards, host):
        argv = ["ssh", *host.ssh_options, "-N", "-o", "BatchMode=yes", "-o", "ControlPath=none", "-o", "ServerAliveInterval=15", *forwards, host.ssh]
        self.tunnels.append(subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL))

    def http(self, method, path, body=None, token=None, form=False, port=None):
        connection = http.client.HTTPConnection("127.0.0.1", port or self.relay_port, timeout=20)
        headers = {}
        if body is not None:
            headers["Content-Type"] = "application/x-www-form-urlencoded" if form else "application/json"
            body = urllib.parse.urlencode(body) if form else json.dumps(body)
        if token:
            headers["Authorization"] = "Bearer " + token
        try:
            connection.request(method, path, body, headers)
            answer = connection.getresponse()
            raw = answer.read().decode("utf-8", "replace")
        finally:
            connection.close()
        try:
            return answer.status, json.loads(raw)
        except ValueError:
            return answer.status, {"text": raw[:400]}

    def healthy(self):
        try:
            return self.http("GET", "/api/account/v1/health")[0] == 200
        except (OSError, http.client.HTTPException):
            return False

    def mail(self, after, refused=lambda: None):
        """The link of the first mail sent once there were `after` of them."""

        def look():
            need(refused() is None, "no mail was sent: %s" % refused())
            mail = self.relay_host("latest-mail")
            return mail["url"] if mail["count"] > after else None

        return self.until("mailed link", look, 30)[0]

    def mails(self):
        return self.relay_host("latest-mail")["count"]

    def sign_in(self, machine):
        """`ferryx-cli account login`, approved by the mailed link as the owner would."""
        before = self.mails()
        done = {}

        def login():
            try:
                done["answer"] = machine.cli("account", "login", "--email", EMAIL, "--origin", self.origin, ok=False, timeout=120)
            except (Failed, NotRun) as error:
                done["answer"] = {"_rc": -1, "_err": str(error)}

        waiting = threading.Thread(target=login)
        waiting.start()
        try:
            link = urllib.parse.urlsplit(self.mail(before, lambda: done.get("answer")))
            query = dict(urllib.parse.parse_qsl(link.query))
            status, answer = self.http("POST", link.path, {"code": query["code"], "token": query["token"]}, form=True)
            need(status == 200, "the approval answered %s: %s" % (status, answer))
        finally:
            waiting.join()
        need(done["answer"]["_rc"] == 0, "account login on %s: %s" % (machine.name, json.dumps(done["answer"])))
        return done["answer"]

    def browser_link(self):
        """A one-time link that signs a browser in, as the login page asks for it."""
        before = self.mails()
        status, answer = self.http("POST", "/api/account/v1/login/request", {"email": EMAIL})
        need(status in (200, 202), "login/request answered %s: %s" % (status, answer))
        return self.mail(before)

    def chat_log(self):
        return [json.loads(line) for line in self.relay_host("file", path="chat.jsonl")["text"].splitlines()]

    def clean(self):
        for name, host in self.hosts.items():
            try:
                self.measured("cleaned %s" % name, host("clean", wait=300))
            except (Failed, NotRun, subprocess.SubprocessError, OSError) as error:
                self.say("    %s was not cleaned: %s" % (name, error))
        for tunnel in self.tunnels:
            tunnel.terminate()
            tunnel.wait()

    def verdict(self):
        counts = {}
        for outcome, _, _ in self.results.values():
            counts[outcome] = counts.get(outcome, 0) + 1
        self.say("RESULT %s" % json.dumps(counts, sort_keys=True))
        for name, (outcome, title, detail) in self.results.items():
            self.say("  %-7s %s %s%s" % (outcome, name, title, ": " + detail if detail else ""))
        if counts.get("FAIL"):
            return 1
        return 3 if counts.get("NOT RUN") else 0


def load_config(path, changes):
    with open(path, encoding="utf-8") as file:
        config = json.load(file)
    for change in changes:
        key, _, value = change.partition("=")
        *parents, last = key.split(".")
        place = config
        for parent in parents:
            if parent not in place:
                sys.exit("--set %s: there is no '%s'" % (change, parent))
            place = place[parent]
        try:
            place[last] = json.loads(value)
        except ValueError:
            place[last] = value
    for host in config["hosts"].values():
        folders = {key: host[key] for key in ("bin_dir", "mhc_dir") if key in host}
        host["bin"] = {name: path.format(**folders) for name, path in host["bin"].items()}
    return config
