#!/usr/bin/env python3
"""Works with the machines that `run.py --keep` left running.

  kept.py --config <the same config> [--set KEY=VALUE] <command>

  link                     prints the newest mailed sign-in link, to approve a client that asked for one
  stop <machine> [--kill]  stops the daemon of a, b, c or d
  start <machine>          starts it again
  cli <machine> <args...>  runs ferryx-cli there
  chats                    registers the fake harness and makes an answered chat on default (a) and work (b)
  tunnel                   leaves a detached ssh tunnel to the relay running and prints its pid
  down                     ends the machines, relay, fake chat server and tunnel
"""
import argparse
import json
import os
import signal
import subprocess
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from rig import Rig, load_config  # noqa: E402
from run import web_chat  # noqa: E402

PID_FILE = os.path.expanduser("~/.cache/psl-t9-tunnel.pid")


def tunnel(rig):
    ssh = rig.relay_host.config
    port = "127.0.0.1:%d:127.0.0.1:%d" % (rig.relay_port, rig.relay_port)
    log = open(PID_FILE + ".log", "ab")
    child = subprocess.Popen(["ssh", "-F", os.path.expanduser(ssh["ssh_config"]), "-o", "ExitOnForwardFailure=yes", "-o", "ServerAliveInterval=20", "-N", "-L", port, ssh["ssh"]], stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
    with open(PID_FILE, "w") as file:
        file.write(str(child.pid))
    print("tunnel pid %d" % child.pid)


def tunnel_down():
    if not os.path.exists(PID_FILE):
        return
    pid = int(open(PID_FILE).read())
    command = subprocess.run(["ps", "-p", str(pid), "-o", "command="], capture_output=True, text=True).stdout
    if "ssh -F" in command and "-N -L" in command:
        os.kill(pid, signal.SIGTERM)
    os.unlink(PID_FILE)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--config", required=True)
    parser.add_argument("--set", action="append", default=[])
    parser.add_argument("command", choices=["link", "stop", "start", "cli", "chats", "tunnel", "down"])
    parser.add_argument("rest", nargs=argparse.REMAINDER)
    args = parser.parse_args()
    rig = Rig(load_config(args.config, args.set), os.path.expanduser("~/.cache/psl-t9-kept.log"))
    rig.connect_hosts()
    for name, machine in rig.machines.items():
        machine.dir = machine.host.root + "/" + name
    if args.command == "link":
        print(rig.relay_host("latest-mail")["url"])
    elif args.command == "stop":
        print(rig.machine(args.rest[0]).stop("--kill" in args.rest))
    elif args.command == "start":
        print(rig.machine(args.rest[0]).start())
    elif args.command == "cli":
        print(json.dumps(rig.machine(args.rest[0]).cli(*args.rest[1:], ok=False), indent=1))
    elif args.command == "chats":
        for name, bot in (("a", "default"), ("b", "work")):
            print(bot, web_chat(rig, rig.machine(name), bot)["thread"])
    elif args.command == "tunnel":
        tunnel(rig)
    else:
        tunnel_down()
        rig.clean()


if __name__ == "__main__":
    main()
