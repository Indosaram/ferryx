"""Box half of the Ferryx credential tunnel. Python standard library only.

One byte stream to the host carries every frame: `type:u8 stream:u32 length:u32 payload`, big
endian. This process runs the command, listens for its HTTP(S) proxy traffic on loopback, and
splits that traffic: a bound host becomes an OPEN to the host, which holds the credentials;
anything else is dialled from here, so the user's own network is never reachable from the box.

The stream is stdin/stdout under `ssh -T`, or one WebSocket client with `--listen PORT TOKEN_FILE`.
"""

import base64
import hashlib
import hmac
import json
import os
import secrets
import shutil
import signal
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time

MAGIC = b"\nFXTUNNEL1\n"
READY, OPEN, OPENED, REFUSED, DATA, CLOSE, WINDOW, RUN, EXIT, SIGNAL, PING, PONG = range(1, 13)
STDOUT, STDERR = 1, 2
WINDOW_BYTES = 2 * 1024 * 1024
CHUNK = 64 * 1024
SILENCE_SECONDS = 90
KILL_GRACE_SECONDS = 5
SYSTEM_BUNDLES = (
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
)


class Closed(Exception):
    pass


class FdChannel:
    def read(self, size):
        data = os.read(0, size)
        if not data:
            raise Closed()
        return data

    def write(self, data):
        view = memoryview(data)
        while view:
            view = view[os.write(1, view):]


class WebSocketChannel:
    """Server side of one WebSocket connection, binary messages only."""

    def __init__(self, conn, rest):
        self.conn, self.raw, self.payload = conn, rest, b""

    def _exact(self, size):
        while len(self.raw) < size:
            data = self.conn.recv(65536)
            if not data:
                raise Closed()
            self.raw += data
        out, self.raw = self.raw[:size], self.raw[size:]
        return out

    def read(self, size):
        while not self.payload:
            first, second = self._exact(2)
            length = second & 127
            if length == 126:
                length = struct.unpack("!H", self._exact(2))[0]
            elif length == 127:
                length = struct.unpack("!Q", self._exact(8))[0]
            if not second & 128 or length > 1 << 20:
                raise Closed()
            mask, body = self._exact(4), self._exact(length)
            key = (mask * (length // 4 + 1))[:length]
            body = (int.from_bytes(body, "big") ^ int.from_bytes(key, "big")).to_bytes(length, "big")
            opcode = first & 15
            if opcode == 8:
                raise Closed()
            if opcode == 9:
                self._message(0x8A, body)
            elif opcode in (0, 2):
                self.payload = body
        out, self.payload = self.payload[:size], self.payload[size:]
        return out

    def _message(self, head, body):
        length = len(body)
        if length < 126:
            size = struct.pack("!B", length)
        elif length < 65536:
            size = struct.pack("!BH", 126, length)
        else:
            size = struct.pack("!BQ", 127, length)
        with WS_LOCK:
            self.conn.sendall(bytes([head]) + size + body)

    def write(self, data):
        self._message(0x82, data)


WS_LOCK = threading.Lock()


def accept_websocket(port, token_file):
    """Take exactly one authenticated client, then stop listening."""
    with open(token_file) as handle:
        token = handle.read().strip()
    os.unlink(token_file)
    server = socket.socket()
    server.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    server.bind(("0.0.0.0", port))
    server.listen(4)
    server.settimeout(SILENCE_SECONDS)
    while True:
        conn, _ = server.accept()
        conn.settimeout(20)
        try:
            head, rest = read_head(conn)
            headers = parse_headers(head)
            key = headers.get("sec-websocket-key")
            if key and hmac.compare_digest(headers.get("x-ferryx-tunnel", ""), token):
                digest = hashlib.sha1((key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11").encode()).digest()
                conn.sendall(
                    b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n"
                    b"Sec-WebSocket-Accept: " + base64.b64encode(digest) + b"\r\n\r\n"
                )
                conn.settimeout(None)
                server.close()
                return WebSocketChannel(conn, rest)
            conn.sendall(b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        except (OSError, ValueError, Closed):
            pass
        conn.close()


def read_head(conn):
    data = b""
    while b"\r\n\r\n" not in data:
        if len(data) > 65536:
            raise ValueError("request head too large")
        part = conn.recv(8192)
        if not part:
            raise Closed()
        data += part
    head, rest = data.split(b"\r\n\r\n", 1)
    return head.decode("latin-1"), rest


def parse_headers(head):
    pairs = (line.split(":", 1) for line in head.split("\r\n")[1:] if ":" in line)
    return {name.strip().lower(): value.strip() for name, value in pairs}


class Stream:
    """One flow-controlled stream. Credit is what the peer still accepts from us."""

    def __init__(self, tunnel, ident):
        self.tunnel, self.ident = tunnel, ident
        self.credit, self.inbox, self.closed, self.opened = WINDOW_BYTES, [], False, None
        self.unacked = 0
        self.cond = threading.Condition()

    def send(self, data):
        while data:
            with self.cond:
                while self.credit == 0 and not self.closed:
                    self.cond.wait()
                if self.closed:
                    raise Closed()
                part = data[: min(self.credit, CHUNK)]
                self.credit -= len(part)
            self.tunnel.send(DATA, self.ident, part)
            data = data[len(part):]

    def receive(self):
        with self.cond:
            while not self.inbox and not self.closed:
                self.cond.wait()
            if not self.inbox:
                return b""
            data = self.inbox.pop(0)
            self.unacked += len(data)
            ack = 0
            if self.unacked >= WINDOW_BYTES // 4 or not self.inbox:
                ack = self.unacked
                self.unacked = 0
        if ack:
            self.tunnel.send(WINDOW, self.ident, struct.pack("!I", ack))
        return data

    def event(self, change):
        with self.cond:
            change()
            self.cond.notify_all()


class Tunnel:
    def __init__(self, channel):
        self.channel, self.lock, self.buffer = channel, threading.Lock(), b""
        self.streams, self.next_id, self.last_seen = {}, 16, time.monotonic()
        self.child, self.work, self.env_file, self.ending = None, None, None, threading.Event()
        self.bindings, self.credential = [], secrets.token_urlsafe(24)

    # -- frames -------------------------------------------------------------------------------
    def send(self, kind, ident=0, payload=b""):
        frame = struct.pack("!BII", kind, ident, len(payload)) + payload
        with self.lock:
            self.channel.write(frame)

    def exact(self, size):
        while len(self.buffer) < size:
            self.buffer += self.channel.read(65536)
        out, self.buffer = self.buffer[:size], self.buffer[size:]
        return out

    def serve(self):
        with self.lock:
            self.channel.write(MAGIC)
        self.send(READY)
        threading.Thread(target=self.watch, daemon=True).start()
        try:
            while True:
                kind, ident, size = struct.unpack("!BII", self.exact(9))
                payload = self.exact(size)
                self.last_seen = time.monotonic()
                self.handle(kind, ident, payload)
        except (Closed, OSError):
            pass
        self.shutdown()

    def handle(self, kind, ident, payload):
        stream = self.streams.get(ident)
        if kind == PING:
            self.send(PONG)
        elif kind == RUN:
            threading.Thread(target=self.run, args=(json.loads(payload),), daemon=True).start()
        elif kind == SIGNAL:
            self.kill(struct.unpack("!I", payload)[0])
        elif stream is None:
            return
        elif kind == DATA:
            stream.event(lambda: stream.inbox.append(payload))
        elif kind == WINDOW:
            size = struct.unpack("!I", payload)[0]
            stream.event(lambda: setattr(stream, "credit", stream.credit + size))
        elif kind == CLOSE:
            stream.event(lambda: setattr(stream, "closed", True))
        elif kind in (OPENED, REFUSED):
            answer = (kind == OPENED, payload.decode("utf-8", "replace"))
            stream.event(lambda: setattr(stream, "opened", answer))

    def watch(self):
        """A host that vanished without closing the stream must not leave the command running."""
        while time.monotonic() - self.last_seen < SILENCE_SECONDS:
            time.sleep(5)
        self.shutdown()

    # -- the command --------------------------------------------------------------------------
    def kill(self, number):
        if self.child is not None:
            try:
                os.killpg(self.child.pid, number)
            except (ProcessLookupError, PermissionError):
                pass

    def shutdown(self):
        if self.ending.is_set():
            threading.Event().wait()
        self.ending.set()
        self.kill(signal.SIGTERM)
        deadline = time.monotonic() + KILL_GRACE_SECONDS
        while self.child is not None and self.child.poll() is None and time.monotonic() < deadline:
            time.sleep(0.1)
        self.kill(signal.SIGKILL)
        if self.work:
            shutil.rmtree(self.work, ignore_errors=True)
        if self.env_file and os.path.exists(self.env_file):
            os.unlink(self.env_file)
        os._exit(0)

    def run(self, spec):
        try:
            env = self.prepare(spec)
            if not spec["argv"]:
                self.env_file = os.path.expanduser(spec["envFile"])
                write_private(self.env_file, "".join(
                    "export %s='%s'\n" % (name, value.replace("'", "'\\''")) for name, value in env.items()
                ))
                self.send(OPENED)
                return
            streams = [self.stream(STDOUT), self.stream(STDERR)]
            self.child = subprocess.Popen(
                spec["argv"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                cwd=os.path.expanduser(spec["cwd"]) if spec["cwd"] else None,
                env={**os.environ, **env},
                start_new_session=True,
            )
        except FileNotFoundError as error:
            return self.finish(127, "cannot start: %s" % error)
        except (OSError, ValueError, KeyError) as error:
            return self.finish(126, "cannot start: %s" % error)
        pumps = [
            threading.Thread(target=self.pump_output, args=(pipe, stream), daemon=True)
            for pipe, stream in zip((self.child.stdout, self.child.stderr), streams)
        ]
        for pump in pumps:
            pump.start()
        code = self.child.wait()
        self.kill(signal.SIGKILL)
        for pump, stream in zip(pumps, streams):
            pump.join(KILL_GRACE_SECONDS)
            # Still running with no credit means the host is slow to read, so the rest is waited
            # for. With credit left, only a detached process still holds the pipe open.
            while pump.is_alive() and stream.credit == 0 and not stream.closed:
                pump.join(KILL_GRACE_SECONDS)
        self.finish(128 - code if code < 0 else code, "")

    def finish(self, code, detail):
        self.send(EXIT, 0, struct.pack("!I", code) + detail.encode())

    def pump_output(self, pipe, stream):
        try:
            while True:
                data = os.read(pipe.fileno(), CHUNK)
                if not data:
                    return
                stream.send(data)
        except (Closed, OSError):
            pass

    def prepare(self, spec):
        self.bindings = [(host.lower(), port) for host, port in spec["bindings"]]
        server = socket.socket()
        server.bind(("127.0.0.1", 0))
        server.listen(128)
        threading.Thread(target=self.accept, args=(server,), daemon=True).start()
        port = server.getsockname()[1]
        self.work = tempfile.mkdtemp(prefix="ferryx-proxy-")
        session = os.path.join(self.work, "session-ca.pem")
        bundle = os.path.join(self.work, "bundle.pem")
        write_private(session, spec["ca"])
        write_private(bundle, system_roots() + "\n" + spec["ca"])
        env = dict(spec["env"])
        proxy = "http://fx:%s@127.0.0.1:%d" % (self.credential, port)
        for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY"):
            env[name] = env[name.lower()] = proxy
        env["NO_PROXY"] = env["no_proxy"] = "localhost,127.0.0.1,::1"
        for name in ("SSL_CERT_FILE", "REQUESTS_CA_BUNDLE", "CURL_CA_BUNDLE", "GIT_SSL_CAINFO"):
            env[name] = bundle
        env.update(NODE_EXTRA_CA_CERTS=session, NODE_USE_ENV_PROXY="1", GIT_TERMINAL_PROMPT="0")
        for name, target in spec["baseUrls"].items():
            env[name] = "http://127.0.0.1:%d/%s/%s" % (port, self.credential, target)
        return env

    # -- the loopback proxy -------------------------------------------------------------------
    def stream(self, ident=None):
        with self.lock:
            if ident is None:
                ident, self.next_id = self.next_id, self.next_id + 1
            self.streams[ident] = stream = Stream(self, ident)
        return stream

    def accept(self, server):
        while True:
            conn, _ = server.accept()
            threading.Thread(target=self.client, args=(conn,), daemon=True).start()

    def client(self, conn):
        try:
            self.route(conn)
        except (Closed, OSError, ValueError):
            pass
        finally:
            conn.close()

    def route(self, conn):
        head, rest = read_head(conn)
        lines = head.split("\r\n")
        method, target, version = lines[0].split(" ", 2)
        if target.startswith("/"):
            # Base-URL mode: /<credential>/<host>[:port]/<path>, for clients that ignore proxies.
            parts = target.split("/", 3)
            if len(parts) < 3 or not hmac.compare_digest(parts[1].encode(), self.credential.encode()):
                return reply(conn, 403, "unknown path")
            host, port = split_authority(parts[2], 443)
            if not self.bound(host, port):
                return reply(conn, 403, "%s is not bound to a credential" % host)
            path = "/" + (parts[3] if len(parts) > 3 else "")
            return self.relay(conn, host, port, rewrite(lines, method, path, version, parts[2]) + rest)
        given = parse_headers(head).get("proxy-authorization", "")
        wanted = "Basic " + base64.b64encode(("fx:" + self.credential).encode()).decode()
        if not hmac.compare_digest(given.encode(), wanted.encode()):
            return reply(conn, 407, "proxy credential required", 'Proxy-Authenticate: Basic realm="ferryx"\r\n')
        if method == "CONNECT":
            host, port = split_authority(target, 443)
            return self.relay(conn, host, port, rest, connect=True)
        if not target.lower().startswith("http://"):
            return reply(conn, 400, "unsupported proxy request")
        authority, _, path = target[7:].partition("/")
        host, port = split_authority(authority, 80)
        return self.relay(conn, host, port, rewrite(lines, method, "/" + path, version, authority) + rest)

    def bound(self, host, port):
        host = host.lower()
        return any(
            port == wanted and (host == name or (name.startswith("*.") and host.endswith(name[1:]) and len(host) > len(name) - 1))
            for name, wanted in self.bindings
        )

    def relay(self, conn, host, port, first, connect=False):
        if not self.bound(host, port):
            try:
                upstream = socket.create_connection((host, port), 30)
            except OSError as error:
                return reply(conn, 502, "cannot reach %s:%d: %s" % (host, port, error))
            upstream.settimeout(None)
            if connect:
                conn.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            upstream.sendall(first)
            return splice(conn, upstream)
        stream = self.stream()
        try:
            self.send(OPEN, stream.ident, json.dumps({"host": host, "port": port}).encode())
            with stream.cond:
                while stream.opened is None and not stream.closed:
                    stream.cond.wait()
            accepted, detail = stream.opened or (False, "the tunnel closed")
            if not accepted:
                return reply(conn, 502, detail)
            if connect:
                conn.sendall(b"HTTP/1.1 200 Connection established\r\n\r\n")
            if first:
                stream.send(first)
            threading.Thread(target=self.upload, args=(conn, stream), daemon=True).start()
            while True:
                data = stream.receive()
                if not data:
                    return
                conn.sendall(data)
        finally:
            stream.event(lambda: setattr(stream, "closed", True))
            self.streams.pop(stream.ident, None)
            self.send(CLOSE, stream.ident)

    def upload(self, conn, stream):
        try:
            while True:
                data = conn.recv(CHUNK)
                if not data:
                    break
                stream.send(data)
        except (Closed, OSError):
            pass
        stream.event(lambda: setattr(stream, "closed", True))


def split_authority(text, default):
    host, colon, port = text.rpartition(":")
    if colon and port.isdigit() and not host.endswith(":"):
        return host.strip("[]"), int(port)
    return text.strip("[]"), default


def rewrite(lines, method, path, version, authority):
    """One request per connection, so a kept-alive client cannot reach a second host on it."""
    dropped = ("proxy-authorization:", "proxy-connection:", "connection:", "host:")
    kept = [line for line in lines[1:] if not line.lower().startswith(dropped)]
    head = ["%s %s %s" % (method, path, version), "Host: " + authority, "Connection: close"] + kept
    return ("\r\n".join(head) + "\r\n\r\n").encode("latin-1")


def reply(conn, status, detail, extra=""):
    body = ("ferryx proxy: %s\n" % detail).encode()
    conn.sendall((
        "HTTP/1.1 %d Ferryx\r\n%sContent-Type: text/plain\r\nContent-Length: %d\r\nConnection: close\r\n\r\n"
        % (status, extra, len(body))
    ).encode() + body)


def splice(left, right):
    def copy(source, sink):
        try:
            while True:
                data = source.recv(65536)
                if not data:
                    break
                sink.sendall(data)
        except OSError:
            pass
        try:
            sink.shutdown(socket.SHUT_WR)
        except OSError:
            pass

    upload = threading.Thread(target=copy, args=(left, right), daemon=True)
    upload.start()
    copy(right, left)
    # An upstream that finished answering ends the exchange even when the client keeps its half open.
    upload.join(KILL_GRACE_SECONDS)
    right.close()


def system_roots():
    for path in (os.environ.get("SSL_CERT_FILE"), ssl.get_default_verify_paths().cafile, *SYSTEM_BUNDLES):
        if path and os.path.isfile(path):
            with open(path) as handle:
                return handle.read()
    raise ValueError("this box has no system CA bundle")


def write_private(path, text):
    os.makedirs(os.path.dirname(path), mode=0o700, exist_ok=True)
    handle = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(handle, "w") as out:
        out.write(text)


def main(argv):
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    signal.signal(signal.SIGPIPE, signal.SIG_IGN)
    channel = accept_websocket(int(argv[1]), argv[2]) if argv[:1] == ["--listen"] else FdChannel()
    Tunnel(channel).serve()


main(sys.argv[1:])
