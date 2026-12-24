#!/usr/bin/env python3
"""Loopback stand-in for Slack and the end of the line for everything else. Standard library only.

    fake_chat.py <port> <log.jsonl>

Slack: the hub is pointed here with FERRYX_HUB_SLACK_API. The Web API methods it calls and one
Socket Mode websocket per app token are served, and files below /files/; `POST /_qa/inject {token, event}` delivers an
event to the sockets of one app token.

Telegram: the hub's base URL is fixed to https://api.telegram.org, so no local server can answer
in its place. The daemons get this port as HTTPS_PROXY instead: every CONNECT is written down with
its host and refused, which proves both that a connector tried and that nothing left the host.

Tokens are written down as the first 12 hex digits of their SHA-256.
"""
import base64
import hashlib
import json
import struct
import sys
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qsl

PORT, LOG = int(sys.argv[1]), open(sys.argv[2], "a", buffering=1, encoding="utf-8")
lock = threading.Lock()
sockets = {}
tickets = {}
sequence = 0


def tag(token):
    return hashlib.sha256(token.encode()).hexdigest()[:12]


def log(kind, **fields):
    with lock:
        LOG.write(json.dumps({"at": round(time.time(), 3), "kind": kind, **fields}) + "\n")


def answer(method, body):
    global sequence
    channel = body.get("channel") or "CPSLHOME"
    if method == "auth.test":
        return {"user_id": "UPSLBOT", "team_id": "TPSL", "bot_id": "BPSL", "user": "psl", "team": "psl", "url": "http://127.0.0.1/"}
    if method == "conversations.open":
        return {"channel": {"id": "DPSLOWNER"}}
    if method in ("conversations.history", "conversations.replies"):
        return {"messages": [], "has_more": False}
    if method == "conversations.info":
        return {"channel": {"id": channel, "name": "psl"}}
    if method == "users.info":
        return {"user": {"id": body.get("user"), "name": "owner", "real_name": "PSL Owner"}}
    if method in ("chat.postMessage", "chat.postEphemeral", "chat.update"):
        with lock:
            sequence += 1
            return {"channel": channel, "ts": body.get("ts") or "%d.%06d" % (time.time(), sequence)}
    return {}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, format, *args):
        pass

    def reply(self, value, status=200):
        raw = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_CONNECT(self):
        log("connect", host=self.path)
        self.close_connection = True
        self.reply({"error": "the test network has no way out"}, 403)

    def do_GET(self):
        if self.path.startswith("/files/"):
            # The file says by itself which bot's token fetched it.
            token = tag(self.headers.get("Authorization", "").removeprefix("Bearer "))
            log("file", path=self.path, token=token)
            raw = ("%s fetched by %s\n" % (self.path, token)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "text/plain")
            self.send_header("Content-Length", str(len(raw)))
            self.end_headers()
            return self.wfile.write(raw)
        if not self.path.startswith("/socket/"):
            return self.reply({"ok": False}, 404)
        token = tickets.pop(self.path.rsplit("/", 1)[1], None)
        key = self.headers.get("Sec-WebSocket-Key")
        if token is None or key is None:
            return self.reply({"ok": False}, 403)
        accept = base64.b64encode(hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()).decode()
        self.send_response(101)
        for name, value in (("Upgrade", "websocket"), ("Connection", "Upgrade"), ("Sec-WebSocket-Accept", accept)):
            self.send_header(name, value)
        self.end_headers()
        self.close_connection = True
        with lock:
            sockets.setdefault(token, []).append(self)
        log("socket-open", token=token)
        try:
            self.frame(1, json.dumps({"type": "hello", "num_connections": 1}).encode())
            while self.receive(token):
                pass
        except OSError:
            pass
        with lock:
            sockets[token].remove(self)
        log("socket-close", token=token)

    def frame(self, opcode, payload):
        size = len(payload)
        head = bytes([0x80 | opcode]) + (bytes([size]) if size < 126 else struct.pack("!BH", 126, size) if size < 65536 else struct.pack("!BQ", 127, size))
        self.wfile.write(head + payload)
        self.wfile.flush()

    def receive(self, token):
        head = self.rfile.read(2)
        if len(head) < 2 or head[0] & 15 == 8:
            return False
        size = head[1] & 127
        if size > 125:
            size = struct.unpack("!H" if size == 126 else "!Q", self.rfile.read(2 if size == 126 else 8))[0]
        mask = self.rfile.read(4) if head[1] & 128 else b"\0\0\0\0"
        payload = bytes(byte ^ mask[index % 4] for index, byte in enumerate(self.rfile.read(size)))
        if head[0] & 15 == 9:
            self.frame(10, payload)
        elif head[0] & 15 == 1:
            log("socket-ack", token=token, body=json.loads(payload))
        return True

    def do_POST(self):
        raw = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode("utf-8", "replace")
        body = json.loads(raw) if raw.startswith("{") else dict(parse_qsl(raw))
        method = self.path.split("?")[0].strip("/")
        if method == "_qa/inject":
            envelope = {"envelope_id": str(uuid.uuid4()), "type": "events_api", "accepts_response_payload": False, "payload": body["payload"]}
            with lock:
                targets = list(sockets.get(body["token"], []))
            for target in targets:
                target.frame(1, json.dumps(envelope).encode())
            log("inject", token=body["token"], sockets=len(targets))
            return self.reply({"sent": len(targets), "envelope_id": envelope["envelope_id"]})
        token = tag(self.headers.get("Authorization", "").removeprefix("Bearer "))
        log("slack", method=method, token=token, body=body)
        if method == "apps.connections.open":
            ticket = uuid.uuid4().hex
            tickets[ticket] = token
            return self.reply({"ok": True, "url": "ws://127.0.0.1:%d/socket/%s" % (PORT, ticket)})
        return self.reply({"ok": True, **answer(method, body)})


ThreadingHTTPServer.daemon_threads = True
ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
