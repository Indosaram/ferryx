#!/usr/bin/env python3
"""Host side of the per-supervisor-lease end-to-end check (run.py copies it to every host).

One call is one JSON request on stdin and one JSON answer on stdout. Standard library only; runs on
Linux, macOS and Windows. Everything it starts or writes is below the run root it is given:

    <root>/<instance>/{home,data,run,sessions,account,tmp,daemon.log}
    <root>/procs.json        what this run started: pid, start time and command
    <root>/runs              the id of every run that started something here, until `clean` leaves nothing

Isolation. Every process gets a clean environment built here (nothing is inherited but PATH and the
locale), with its own HOME and FERRYX_* directories. HTTPS_PROXY names the run's fake chat server,
which records and refuses every CONNECT, so no request leaves for a real service. Where a Linux host
has namespaces an instance also runs in its own mount and network namespace (bwrap): the owner's home and /tmp are not
there, and the relay and the fake chat server are the only addresses it reaches. Where it has none, gate.c leads
the daemon's connections to the relay through a process of its own that can be ended. A process is only
ever signalled when its pid still has the start time recorded for it.
"""
import glob
import hashlib
import json
import os
import re
import shutil
import signal
import socket
import sqlite3
import subprocess
import sys
import threading
import time

WINDOWS = os.name == "nt"
LINUX = sys.platform.startswith("linux")
# Files and pids of other processes offer nothing to subscribe to portably; waits look this often,
# always with a deadline.
LOOK = 0.2
PROTOCOL = 6


def remove_tree(path):
    """Removes a folder of the harness, also Git's read-only objects, which Windows keeps otherwise."""
    if WINDOWS:
        for folder, _, names in os.walk(path):
            for name in names:
                os.chmod(os.path.join(folder, name), 0o600)
    shutil.rmtree(path)


class Refused(Exception):
    pass


def started_at(pid):
    """The start time of `pid` as its system tells it, or None when there is no such process."""
    if LINUX:
        try:
            with open("/proc/%d/stat" % pid) as stat:
                fields = stat.read().rsplit(")", 1)[1].split()
        except OSError:
            return None
        return None if fields[0] == "Z" else fields[19]
    if WINDOWS:
        out = powershell("$p=Get-Process -Id %d -ErrorAction SilentlyContinue; if($p){$p.StartTime.Ticks}" % pid)
        return out.strip() or None
    out = subprocess.run(["ps", "-o", "stat=,lstart=", "-p", str(pid)], capture_output=True, text=True).stdout.split(None, 1)
    return out[1].strip() if len(out) == 2 and not out[0].startswith("Z") else None


def powershell(script):
    done = subprocess.run(["powershell", "-NoProfile", "-Command", script], capture_output=True, text=True)
    return done.stdout


class Procs:
    def __init__(self, root):
        self.path = os.path.join(root, "procs.json")
        self.runs_path = os.path.join(root, "runs")

    def runs(self):
        try:
            with open(self.runs_path) as file:
                return set(file.read().split())
        except FileNotFoundError:
            return set()

    def note_run(self, run):
        """Written down before anything carries it: a later run cleans up after this one by it."""
        if run not in self.runs():
            with open(self.runs_path, "a") as file:
                file.write(run + "\n")

    def forget_runs(self):
        if os.path.exists(self.runs_path):
            os.unlink(self.runs_path)

    def read(self):
        try:
            with open(self.path) as file:
                return json.load(file)
        except FileNotFoundError:
            return {}

    def write(self, procs):
        staged = "%s.%d" % (self.path, os.getpid())
        with open(staged, "w") as file:
            json.dump(procs, file, indent=1)
        os.replace(staged, self.path)

    def alive(self, name):
        proc = self.read().get(name)
        return proc if proc and started_at(proc["pid"]) == proc["started"] else None

    def add(self, name, pid, argv, group=None):
        started = started_at(pid)
        if started is None:
            raise Refused("%s ended at once" % name)
        procs = self.read()
        procs[name] = {"pid": pid, "started": started, "argv": argv[:1], "group": group}
        self.write(procs)
        return pid

    def forget(self, name):
        procs = self.read()
        procs.pop(name, None)
        self.write(procs)


def spawn(procs, name, argv, env, log, cwd=None):
    if procs.alive(name):
        raise Refused("%s already runs" % name)
    procs.note_run(env["PSLQA_RUN"])
    # Windows: CREATE_NEW_PROCESS_GROUP and DETACHED_PROCESS, what start_new_session is elsewhere, and
    # CREATE_BREAKAWAY_FROM_JOB, or it ends with the ssh session.
    flags = 0x00000200 | 0x00000008 | 0x01000000 if WINDOWS else 0
    with open(log, "ab") as out:
        child = subprocess.Popen(argv, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=out, stderr=out, close_fds=True, creationflags=flags, start_new_session=not WINDOWS)
    return procs.add(name, child.pid, argv)


def gone(pid, started, timeout):
    deadline = time.monotonic() + timeout
    while started_at(pid) == started:
        if time.monotonic() > deadline:
            return False
        time.sleep(LOOK)
    return True


def end_group(proc):
    """What shared the jail with the daemon: the jail itself and its way to the relay."""
    if proc.get("group"):
        try:
            os.killpg(proc["group"], signal.SIGKILL)
        except ProcessLookupError:
            pass


def stop(procs, name, kill=False, timeout=30):
    proc = procs.alive(name)
    if not proc:
        procs.forget(name)
        return {"stopped": False, "was": "gone"}
    pid = proc["pid"]
    if WINDOWS:
        subprocess.run(["taskkill", "/F", "/PID", str(pid)], capture_output=True)
    else:
        os.kill(pid, signal.SIGCONT)
        os.kill(pid, signal.SIGKILL if kill else signal.SIGTERM)
    ended = gone(pid, proc["started"], timeout)
    if not ended and not WINDOWS:
        os.kill(pid, signal.SIGKILL)
        if not gone(pid, proc["started"], 10):
            raise Refused("%s (pid %d) did not end" % (name, pid))
    end_group(proc)
    procs.forget(name)
    return {"stopped": True, "pid": pid, "killed": kill or not ended}


class Instance:
    def __init__(self, root, spec):
        self.root = root
        self.spec = spec
        self.name = spec["name"]
        self.dir = os.path.join(root, self.name)
        self.home = self.at("home")

    def at(self, *parts):
        return os.path.join(self.dir, *parts)

    def prepare(self):
        for part in ("home", "data", "run", "sessions", "account", "tmp", "net"):
            os.makedirs(self.at(part), exist_ok=True)
            os.chmod(self.at(part), 0o700)
        if self.spec.get("gate_port"):
            built = subprocess.run(["cc", "-shared", "-fPIC", "-o", self.at("net", "gate.so"), os.path.join(self.root, "gate.c"), "-ldl"], capture_output=True, text=True)
            if built.returncode != 0:
                raise Refused("gate.c: %s" % built.stderr[-400:])
        with open(os.path.join(self.home, ".gitconfig"), "w", newline="\n") as config:
            config.write("[user]\n\tname = PSL QA\n\temail = qa@psl.test\n[init]\n\tdefaultBranch = main\n")
            if self.spec.get("autocrlf"):
                config.write("[core]\n\tautocrlf = true\n")
        # A release build takes a plain http relay only with this owner setting beside the variable.
        os.makedirs(self.at("data", "remote"), exist_ok=True)
        os.chmod(self.at("data", "remote"), 0o700)
        settings = self.at("data", "remote", "security-settings.json")
        if not os.path.exists(settings):
            with open(settings, "w") as file:
                json.dump({"allowInsecureRelayEnv": True}, file)
            os.chmod(settings, 0o600)

    def env(self, extra=None):
        spec = self.spec
        path = os.environ.get("PATH", "/usr/bin:/bin")
        env = {
            "PATH": path,
            "HOME": self.home,
            "TMPDIR": self.at("tmp"),
            "LANG": "C.UTF-8" if LINUX else "en_US.UTF-8",
            "PSLQA_RUN": spec["run"],
            "PSLQA_INSTANCE": self.name,
            "FERRYX_RUNTIME_DIR": self.at("run"),
            "FERRYX_DATA_DIR": self.at("data"),
            "FERRYX_SESSION_DIR": self.at("sessions"),
            "FERRYX_ACCOUNT_DATA_DIR": self.at("account"),
            "FERRYX_ACCOUNT_ORIGIN": spec["origin"],
            "FERRYX_RELAY_URL": spec["origin"],
            "FERRYX_ALLOW_INSECURE_RELAY": "1",
            # No device key: on macOS computing one could reach the owner's keychain.
            "FERRYX_ENROLL_DEVICE_KEY": "0",
            "FERRYX_HUB_MHC_BIN": spec["mhc"],
            "FERRYX_HUB_TRACKER_ADDR": "127.0.0.1:%d" % spec["tracker_port"],
            "HTTPS_PROXY": "http://127.0.0.1:%d" % spec["chat_port"],
            "https_proxy": "http://127.0.0.1:%d" % spec["chat_port"],
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
            "GIT_CONFIG_NOSYSTEM": "1",
            "RUST_LOG": "info,ferryx_lib::hub_runtime=debug,ferryx_lib::supervisor_move=debug,ferryx_lib::supervisor_checkpoint=debug",
        }
        if spec.get("gateway_port"):
            env["FERRYX_QA_RUN_ID"] = spec["run"]
            env["FERRYX_QA_GATEWAY_PORT"] = str(spec["gateway_port"])
        if WINDOWS:
            for key in ("SystemRoot", "SystemDrive", "ComSpec", "PATHEXT", "windir", "NUMBER_OF_PROCESSORS", "PROCESSOR_ARCHITECTURE", "USERNAME"):
                if key in os.environ:
                    env[key] = os.environ[key]
            env.update(USERPROFILE=self.home, LOCALAPPDATA=self.at("tmp"), APPDATA=self.at("tmp"), TEMP=self.at("tmp"), TMP=self.at("tmp"))
        env.update(extra or {})
        return env

    def jail(self, argv, network):
        """`argv` in this instance's own view of the host (Linux); unchanged elsewhere."""
        if not self.spec.get("namespaces"):
            return argv
        owner = os.path.expanduser("~")
        jail = ["bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--tmpfs", "/tmp", "--tmpfs", owner, "--tmpfs", "/run/user"]
        for path in self.spec["read_only"]:
            jail += ["--ro-bind", path, path]
        jail += ["--bind", self.dir, self.dir, "--chdir", self.home]
        jail += ["--unshare-uts", "--hostname", "psl-" + self.name]
        if not network:
            # Its loopback is its own; `forward` brings the relay and the chat server in.
            jail += ["--unshare-net"]
        return jail + argv

    def daemon_start(self, procs, timeout):
        spec = self.spec
        argv = [spec["daemon"], "--daemon"]
        if spec.get("namespaces"):
            inner = []
            for port in (spec["relay_port"], spec["chat_port"]):
                sock = self.at("net", "%d.sock" % port)
                self.forward(procs, port)
                inner.append("socat TCP-LISTEN:%d,bind=127.0.0.1,fork,reuseaddr UNIX-CONNECT:%s 2>/dev/null &" % (port, sock))
            argv = self.jail(["sh", "-c", " ".join(inner) + ' exec "$0" "$@"'] + argv, network=False)
        extra = {}
        if spec.get("gate_port"):
            self.gate(procs)
            extra = {"LD_PRELOAD": self.at("net", "gate.so"), "PSLQA_RELAY_PORT": str(spec["relay_port"]), "PSLQA_GATE_PORT": str(spec["gate_port"])}
        pid = spawn(procs, self.name, argv, self.env(extra), self.at("daemon.log"), cwd=self.home)
        if spec.get("namespaces"):
            pid = self.adopt(procs, pid)
        deadline = time.monotonic() + timeout
        while True:
            try:
                self.ask({"type": "supervisorSnapshot"}, timeout=15)
                return {"pid": pid}
            except (OSError, ValueError) as error:
                if not procs.alive(self.name):
                    raise Refused("the daemon of %s ended: %s" % (self.name, tail(self.at("daemon.log"), 2000)))
                if time.monotonic() > deadline:
                    raise Refused("the daemon of %s did not answer: %s" % (self.name, error))
                time.sleep(LOOK)

    def adopt(self, procs, leader):
        """Records the daemon inside of the jail in the place of the jail's first process."""

        def daemon():
            for path in glob.glob("/proc/[0-9]*/cmdline"):
                pid = int(path.split("/")[2])
                try:
                    with open(path, "rb") as file:
                        command = file.read().split(b"\0")
                    if os.getpgid(pid) == leader and command[:2] == [self.spec["daemon"].encode(), b"--daemon"]:
                        return pid
                except OSError:
                    continue
            return None

        found = []
        wait_for(lambda: found.append(daemon()) or found[-1] or not procs.alive(self.name), 20, "the daemon of %s in its jail" % self.name)
        if not found[-1]:
            raise Refused("the jail of %s ended: %s" % (self.name, tail(self.at("daemon.log"), 2000)))
        procs.add(self.name, found[-1], [self.spec["daemon"]], group=leader)
        return found[-1]

    def forward(self, procs, port):
        name = "%s-net-%d" % (self.name, port)
        if procs.alive(name):
            return
        sock = self.at("net", "%d.sock" % port)
        if os.path.exists(sock):
            os.unlink(sock)
        spawn(procs, name, ["socat", "UNIX-LISTEN:%s,fork,mode=600" % sock, "TCP:127.0.0.1:%d" % port], self.env(), self.at("net", "forward.log"))
        wait_for(lambda: os.path.exists(sock), 10, "the forwarder of %s" % self.name)

    def gate(self, procs):
        """The one way of this instance's daemon to the relay."""
        name, port = self.name + "-net-gate", self.spec["gate_port"]
        if procs.alive(name):
            return
        spawn(procs, name, [sys.executable, os.path.join(self.root, "agent.py"), "--gate", str(port), str(self.spec["relay_port"])], self.env(), self.at("net", "gate.log"))
        wait_for(lambda: listens(port), 10, "the gate of %s" % self.name)

    def network(self, procs, up):
        """Connects or cuts this instance's way to the relay, and nobody else's."""
        if self.spec.get("gate_port"):
            if up:
                self.gate(procs)
            else:
                stop(procs, self.name + "-net-gate", kill=True)
            return {"up": up}
        if not self.spec.get("namespaces"):
            raise Refused("%s has no network of its own" % self.name)
        port = self.spec["relay_port"]
        if up:
            self.forward(procs, port)
            return {"up": True}
        name = "%s-net-%d" % (self.name, port)
        proc = procs.alive(name)
        if proc:
            # The listener and its per-connection children are one session of their own.
            os.killpg(proc["pid"], signal.SIGKILL)
            gone(proc["pid"], proc["started"], 10)
            procs.forget(name)
        return {"up": False}

    def connect(self, timeout):
        run = self.at("run")
        if WINDOWS:
            with open(os.path.join(run, "daemon.port")) as file:
                port = int(file.read().strip().rsplit(":", 1)[-1])
            return socket.create_connection(("127.0.0.1", port), timeout=timeout)
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        sock.connect(os.path.join(run, "daemon.sock"))
        return sock

    def ask(self, request, timeout=60):
        hello = {"type": "handshake", "version": PROTOCOL}
        token = self.at("run", "daemon.token")
        if WINDOWS and os.path.exists(token):
            with open(token) as file:
                hello["token"] = file.read().strip()
        with self.connect(timeout) as sock:
            stream = sock.makefile("rwb")

            def exchange(value):
                stream.write(json.dumps(value).encode() + b"\n")
                stream.flush()
                line = stream.readline()
                if not line:
                    raise ValueError("the daemon closed the connection")
                return json.loads(line)

            answer = exchange(hello)
            if answer.get("type") != "handshakeOk":
                raise Refused("handshake: %s" % json.dumps(answer)[:400])
            return exchange(request)

    def run(self, argv, stdin="", cwd=None, timeout=120, env=None):
        if self.spec.get("namespaces"):
            argv = self.jail(argv, network=True)
            if cwd:
                argv[argv.index("--chdir") + 1] = cwd
        started = time.monotonic()
        try:
            done = subprocess.run(argv, input=stdin.encode(), env=self.env(env), cwd=cwd or self.home, capture_output=True, timeout=timeout)
        except subprocess.TimeoutExpired as late:
            return {"rc": 124, "out": text(late.stdout), "err": "timed out after %ss\n%s" % (timeout, text(late.stderr)), "seconds": timeout}
        return {"rc": done.returncode, "out": text(done.stdout), "err": text(done.stderr), "seconds": round(time.monotonic() - started, 2)}

    def path(self, relative):
        path = os.path.normpath(self.at(*relative.split("/")))
        if not path.startswith(self.dir + os.sep):
            raise Refused("%s is outside of the instance" % relative)
        return path


def listens(port):
    with socket.socket() as sock:
        return sock.connect_ex(("127.0.0.1", port)) == 0


def gate(port, target):
    """Passes every connection on `port` on to `target` until the process ends."""

    def pump(source, sink):
        try:
            while True:
                block = source.recv(65536)
                if not block:
                    break
                sink.sendall(block)
            sink.shutdown(socket.SHUT_WR)
        except OSError:
            # One side is gone: so is the connection.
            for end in (source, sink):
                try:
                    end.shutdown(socket.SHUT_RDWR)
                except OSError:
                    pass

    def pass_on(near):
        try:
            far = socket.create_connection(("127.0.0.1", target), timeout=10)
            far.settimeout(None)
        except OSError:
            return near.close()
        back = threading.Thread(target=pump, args=(far, near), daemon=True)
        back.start()
        pump(near, far)
        back.join()
        near.close()
        far.close()

    with socket.create_server(("127.0.0.1", port), backlog=128) as door:
        while True:
            threading.Thread(target=pass_on, args=(door.accept()[0],), daemon=True).start()


def text(raw):
    return (raw or b"").decode("utf-8", "replace")


def tail(path, size):
    try:
        with open(path, "rb") as file:
            file.seek(0, os.SEEK_END)
            file.seek(max(0, file.tell() - size))
            return text(file.read())
    except OSError as error:
        return str(error)


def wait_for(ready, timeout, what):
    deadline = time.monotonic() + timeout
    while not ready():
        if time.monotonic() > deadline:
            raise Refused("%s: not after %ss" % (what, timeout))
        time.sleep(LOOK)


def sha256(path):
    digest = hashlib.sha256()
    with open(path, "rb") as file:
        for block in iter(lambda: file.read(1 << 20), b""):
            digest.update(block)
    return digest.hexdigest()


def files_with(base, marker):
    """Every file below `base` that holds `marker`, git objects of the memory stores included."""
    marker = marker.encode()
    found = []
    for folder, _, names in os.walk(base):
        for name in names:
            path = os.path.join(folder, name)
            try:
                if not os.path.isfile(path):
                    continue
                with open(path, "rb") as file:
                    if marker in file.read():
                        found.append(os.path.relpath(path, base).replace(os.sep, "/"))
            except OSError:
                continue
        if ".git" in _:
            repo = subprocess.run(["git", "-C", folder, "log", "--all", "--oneline", "-S", marker.decode()], capture_output=True, text=True)
            if repo.stdout.strip():
                found.append(os.path.relpath(folder, base).replace(os.sep, "/") + "/.git (history)")
    return sorted(found)


def isolated(pid):
    """Whether a process has a runtime folder of its own: another test's daemon, not the owner's."""
    if WINDOWS:
        return False
    if os.path.isdir("/proc/self"):
        try:
            with open("/proc/%d/environ" % pid, "rb") as file:
                return b"FERRYX_RUNTIME_DIR=" in file.read()
        except OSError:
            return False
    return " FERRYX_RUNTIME_DIR=" in subprocess.run(["ps", "-E", "-ww", "-o", "command=", "-p", str(pid)], capture_output=True, text=True).stdout


def production(root):
    """The owner's Ferryx daemons and gateways on this host, by pid and start time."""
    ours = {proc["pid"] for proc in Procs(root).read().values()}
    if WINDOWS:
        out = powershell("Get-CimInstance Win32_Process | Where-Object { $_.Name -like 'ferryx*' } | ForEach-Object { \"$($_.ProcessId) $($_.CommandLine)\" }")
    else:
        out = subprocess.run(["ps", "-axww", "-o", "pid=,command="], capture_output=True, text=True).stdout
    daemons = {}
    for line in out.splitlines():
        pid, _, command = line.strip().partition(" ")
        if not pid.isdigit() or int(pid) in ours or root in command:
            continue
        program = command.split(" --", 1)[0]
        if re.search(r"ferryx[^/\\]*(\.exe)?\"?$", program) and (" --daemon" in command or "ferryx-relay" in program) and not isolated(int(pid)):
            started = started_at(int(pid))
            if started:
                daemons[pid] = {"started": started, "command": command[:160]}
    return daemons


def room():
    """Whether a Linux host has memory to spare. Its systemd-oomd ends the largest group when swap
    runs out, and that is the owner's daemon with all of his sessions, not a test."""
    if not LINUX:
        return {"short": None}
    with open("/proc/meminfo") as file:
        mb = {line.split(":")[0]: int(line.split()[1]) // 1024 for line in file}
    stalled = 0.0
    # A container may not show it.
    if os.path.exists("/proc/pressure/memory"):
        with open("/proc/pressure/memory") as file:
            stalled = float(re.search(r"full .*avg60=([0-9.]+)", file.read()).group(1))
    seen = {"available_mb": mb["MemAvailable"], "swap_free_mb": mb["SwapFree"], "swap_mb": mb["SwapTotal"], "stalled_percent": stalled}
    short = [what for what, is_short in (
        ("less than 6 GB available", mb["MemAvailable"] < 6144),
        ("more than half of the swap in use", mb["SwapFree"] * 2 < mb["SwapTotal"]),
        ("all tasks stall on memory", stalled > 10),
    ) if is_short]
    return {**seen, "short": ", ".join(short) or None}


def owner_memory():
    """What must survive the run: the owner's memory stores (their history only grows), and the
    files that say which bot his machine hosts."""
    home = os.path.expanduser("~")
    stores = {}
    for repo in glob.glob(os.path.join(home, ".omo", "memory", "agents", "*", "repo")):
        head = subprocess.run(["git", "-C", repo, "rev-parse", "HEAD"], capture_output=True, text=True)
        stores[repo] = head.stdout.strip() if head.returncode == 0 else ""
    kept = {}
    for name in (".ferryx/supervisors.json", ".codex/config.toml", ".claude/settings.json"):
        path = os.path.join(home, *name.split("/"))
        kept[name] = sha256(path) if os.path.isfile(path) else None
    folders = {}
    for folder in glob.glob(os.path.join(home, ".claude", "projects", "*", "memory")) + [os.path.join(home, ".codex", "memories", "extensions", "ad_hoc", "notes")]:
        if os.path.isdir(folder):
            folders[folder] = sorted(os.listdir(folder))
    return {"stores": stores, "kept": kept, "folders": folders}


def owner_unharmed(before, marker):
    now = owner_memory()
    harm = []
    for repo, head in before["stores"].items():
        if head and subprocess.run(["git", "-C", repo, "merge-base", "--is-ancestor", head, "HEAD"], capture_output=True).returncode != 0:
            harm.append("%s no longer contains %s" % (repo, head))
    for name, digest in before["kept"].items():
        if name == ".ferryx/supervisors.json" and now["kept"][name] != digest:
            harm.append("%s changed" % name)
    for folder, names in before["folders"].items():
        gone = sorted(set(names) - set(now["folders"].get(folder, [])))
        if gone:
            harm.append("%s lost %s" % (folder, ", ".join(gone)))
    crossed = []
    for folder in list(now["folders"]) + [os.path.dirname(repo) for repo in now["stores"]]:
        crossed += [os.path.join(folder, path) for path in files_with(folder, marker)]
    return {"harm": harm, "crossed": crossed, "stores": len(before["stores"]), "folders": len(before["folders"])}


def handle(request):
    op, root = request["op"], os.path.expanduser(request["root"])
    os.makedirs(root, exist_ok=True)
    procs = Procs(root)
    if "instance" in request:
        spec = request["instance"]
        one = Instance(root, spec)
        if op == "prepare":
            one.prepare()
            return {"dir": one.dir, "sockets": [len(one.at("run", "daemon.sock")), len(one.at("home", ".ferryx", "hubs", "work", "control.sock"))]}
        if op == "seed":
            # A prepared agent home (its sign-in and settings) becomes this instance's home.
            shutil.copytree(os.path.expanduser(request["from"]), one.home, dirs_exist_ok=True, symlinks=True)
            return {}
        if op == "start":
            return one.daemon_start(procs, request.get("timeout", 90))
        if op == "stop":
            return stop(procs, one.name, kill=request.get("kill", False))
        if op == "pause":
            proc = procs.alive(one.name) or refuse("%s does not run" % one.name)
            os.kill(proc["pid"], signal.SIGSTOP if request["on"] else signal.SIGCONT)
            return {"pid": proc["pid"]}
        if op == "network":
            return one.network(procs, request["up"])
        if op == "kill-when":
            # The daemon dies the moment a file matching one of `globs` is there.
            proc = procs.alive(one.name) or refuse("%s does not run" % one.name)
            patterns = [one.path(pattern) for pattern in request["globs"]]
            before = {path for pattern in patterns for path in glob.glob(pattern)}
            deadline = time.monotonic() + request["timeout"]
            with open(one.at("tmp", "watching"), "w"):
                pass
            # No pause between looks: the files it waits for may live for milliseconds.
            while time.monotonic() < deadline:
                hit = [path for pattern in patterns for path in glob.glob(pattern) if path not in before]
                if hit:
                    os.kill(proc["pid"], signal.SIGKILL)
                    gone(proc["pid"], proc["started"], 10)
                    end_group(proc)
                    procs.forget(one.name)
                    return {"killed": True, "at": [os.path.relpath(path, one.dir) for path in hit]}
            return {"killed": False}
        if op == "ask":
            return one.ask(request["request"], request.get("timeout", 60))
        if op in ("cli", "mhc"):
            binary = spec["cli"] if op == "cli" else spec["mhc"]
            cwd = one.path(request["cwd"]) if request.get("cwd") else None
            procs.note_run(spec["run"])
            return one.run([binary] + request["args"], request.get("stdin", ""), cwd, request.get("timeout", 120), request.get("env"))
        if op == "git":
            return one.run(["git"] + request["args"], cwd=one.path(request["cwd"]))
        if op == "write":
            path = one.path(request["path"])
            os.makedirs(os.path.dirname(path), exist_ok=True)
            staged = path + ".pslqa"
            with open(staged, "w", encoding="utf-8", newline="\n") as file:
                file.write(request["text"])
            if request.get("private"):
                os.chmod(staged, 0o600)
            os.replace(staged, path)
            return {}
        if op == "read":
            path = one.path(request["path"])
            if not os.path.isfile(path):
                return {"text": None}
            with open(path, encoding="utf-8", errors="replace", newline="") as file:
                return {"text": file.read()}
        if op == "remove":
            os.unlink(one.path(request["path"]))
            return {}
        if op == "glob":
            return {"paths": sorted(os.path.relpath(path, one.dir).replace(os.sep, "/") for path in glob.glob(one.path(request["pattern"]), recursive=True))}
        if op == "wait":
            # Until some file matching `pattern` holds `text` (`absent`: until none does).
            pattern, wanted, absent = one.path(request["pattern"]), request.get("text", ""), request.get("absent", False)
            started = time.monotonic()

            def holds():
                for path in glob.glob(pattern, recursive=True):
                    try:
                        with open(path, encoding="utf-8", errors="replace") as file:
                            if wanted in file.read():
                                return path
                    except OSError:
                        continue
                return None

            while True:
                path = holds()
                spent = round(time.monotonic() - started, 2)
                if (path is None) == absent:
                    return {"ok": True, "seconds": spent, "path": path and os.path.relpath(path, one.dir).replace(os.sep, "/")}
                if spent > request["timeout"]:
                    return {"ok": False, "seconds": spent, "path": path and os.path.relpath(path, one.dir).replace(os.sep, "/")}
                time.sleep(LOOK)
        if op == "marker":
            return {"files": files_with(one.dir, request["marker"])}
        if op == "log":
            found = [line for line in tail(one.at("daemon.log"), 4 << 20).splitlines() if re.search(request["pattern"], line)]
            for path in glob.glob(one.at("data", "logs", "*.log")):
                found += [line for line in tail(path, 4 << 20).splitlines() if re.search(request["pattern"], line)]
            return {"lines": found[-request.get("last", 40):]}
        if op == "unmark":
            # A pairing store of before the account's mark: no device says which machine it is.
            if procs.alive(one.name):
                raise Refused("%s runs" % one.name)
            path = one.at("data", "remote", "remote-auth.json")
            with open(path) as file:
                store = json.load(file)

            def strip(value):
                if isinstance(value, list):
                    return sum(strip(item) for item in value)
                if not isinstance(value, dict):
                    return 0
                marks = [value.pop(key) for key in ("account_machine_id", "accountMachineId") if key in value]
                return len([mark for mark in marks if mark]) + sum(strip(item) for item in value.values())

            taken = strip(store)
            with open(path, "w") as file:
                json.dump(store, file)
            return {"marks": taken}
        if op == "runs":
            return {"runs": started_at(request["pid"]) is not None}
        if op == "environ":
            proc = procs.alive(one.name) or refuse("%s does not run" % one.name)
            if not LINUX:
                return {"names": None}
            with open("/proc/%d/environ" % proc["pid"], "rb") as file:
                return {"names": sorted(entry.split(b"=", 1)[0].decode() for entry in file.read().split(b"\0") if entry)}
    if op == "spawn":
        env = {"PATH": os.environ.get("PATH", ""), "LANG": "C.UTF-8", "PSLQA_RUN": request["run"]}
        env.update(request["env"])
        for folder in request.get("dirs", []):
            os.makedirs(os.path.join(root, folder), mode=0o700, exist_ok=True)
        pid = spawn(procs, request["name"], request["argv"], env, os.path.join(root, request["name"] + ".log"), cwd=root)
        port = request.get("port")
        if port:
            def listening():
                if not procs.alive(request["name"]):
                    raise Refused("%s ended: %s" % (request["name"], tail(os.path.join(root, request["name"] + ".log"), 1500)))
                return listens(port)

            wait_for(listening, 60, request["name"])
        return {"pid": pid}
    if op == "halt":
        return stop(procs, request["name"], kill=request.get("kill", False))
    if op == "room":
        return room()
    if op == "free-ports":
        return {"taken": [port for port in request["ports"] if listens(port)]}
    if op == "exec":
        done = subprocess.run(request["argv"], capture_output=True, timeout=request.get("timeout", 120), cwd=root, env={**os.environ, **request.get("env", {})})
        return {"rc": done.returncode, "out": text(done.stdout), "err": text(done.stderr)}
    if op == "latest-mail":
        mails = sorted(glob.glob(os.path.join(root, "relay", "**", "magic-link-*.txt"), recursive=True), key=os.path.getmtime)
        if not mails:
            return {"count": 0, "url": None}
        with open(mails[-1]) as file:
            return {"count": len(mails), "url": file.read().strip()}
    if op == "sql":
        paths = glob.glob(os.path.join(root, request["path"]), recursive=True)
        if len(paths) != 1:
            raise Refused("%s matches %s" % (request["path"], paths))
        with sqlite3.connect("file:%s?mode=ro" % paths[0], uri=True, timeout=10) as db:
            return {"rows": db.execute(request["query"], request.get("args", [])).fetchall()}
    if op == "file":
        with open(os.path.join(root, request["path"]), encoding="utf-8", errors="replace") as file:
            return {"text": file.read()}
    if op == "sha256":
        return {path: sha256(os.path.expanduser(path)) for path in request["paths"]}
    if op == "baseline":
        return {"daemons": production(root), "memory": owner_memory()}
    if op == "unharmed":
        after = production(root)
        lost = {pid: seen for pid, seen in request["before"]["daemons"].items() if after.get(pid, {}).get("started") != seen["started"]}
        return {"lost": lost, "daemons": len(after), **owner_unharmed(request["before"]["memory"], request["marker"])}
    if op == "clean":
        stopped = {name: stop(procs, name) for name in sorted(procs.read(), key=lambda name: ("-net-" in name, name == "relay", name))}
        left = []
        if LINUX:
            tags = {("PSLQA_RUN=" + run).encode() for run in procs.runs() | {request["run"]}}
            for environ in glob.glob("/proc/[0-9]*/environ"):
                pid = int(environ.split("/")[2])
                try:
                    with open(environ, "rb") as file:
                        entries = file.read().split(b"\0")
                except OSError:
                    continue
                # Only what a run on this root started, or its child, carries one of these tags.
                if tags.intersection(entries) and pid != os.getpid():
                    started = started_at(pid)
                    if started:
                        os.kill(pid, signal.SIGKILL)
                        gone(pid, started, 10) or left.append(pid)
        if not left:
            procs.forget_runs()
        return {"stopped": stopped, "left": left}
    if op == "fresh":
        if any(started_at(proc["pid"]) == proc["started"] for proc in procs.read().values()):
            raise Refused("processes of an earlier run still run")
        kept = ("agent.py", "fake_chat.py", "fake_harness.py", "gate.c", "browser.ts", "procs.json", "runs")
        for name in os.listdir(root):
            path = os.path.join(root, name)
            if name not in kept:
                remove_tree(path) if os.path.isdir(path) and not os.path.islink(path) else os.unlink(path)
        return {}
    raise Refused("unknown operation %s" % op)


def refuse(message):
    raise Refused(message)


def main():
    if sys.argv[1:2] == ["--gate"]:
        return gate(int(sys.argv[2]), int(sys.argv[3]))
    try:
        answer = {"ok": handle(json.load(sys.stdin))}
    except (Refused, OSError, ValueError, KeyError, sqlite3.Error, subprocess.SubprocessError) as error:
        answer = {"error": "%s: %s" % (type(error).__name__, error)}
    sys.stdout.write(json.dumps(answer))


if __name__ == "__main__":
    main()
