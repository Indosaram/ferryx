#!/usr/bin/env python3
"""Classify this machine's NAT the way `ferryx-cli direct nat` does, with python3 stdlib only.

For machines that must not build Ferryx (the owner's Mac). One UDP socket sends a STUN binding
request to each of the two default STUN servers (`DEFAULT_STUN_SERVERS` in
crates/ferryx-paired-host/src/direct_connect.rs) and compares the full mapped ip:port (D1.14):
equal -> endpoint_independent; a different port or a different IP -> endpoint_dependent; any
missing answer -> unknown. `udp_out` is `blocked` when no server answered.

Prints the same JSON as `ferryx-cli direct nat` (compact with --json, indented otherwise) and
exits 0; exits 5 with {"reason": "stun_unresolved"} when no server name resolves to IPv4.
"""
import argparse
import json
import os
import socket
import struct
import sys
import time

DEFAULT_STUN_SERVERS = ["stun.l.google.com:19302", "stun.cloudflare.com:3478"]
MAGIC_COOKIE = 0x2112A442
BINDING_REQUEST = 0x0001
BINDING_RESPONSE = 0x0101
ATTR_MAPPED_ADDRESS = 0x0001
ATTR_XOR_MAPPED_ADDRESS = 0x0020
RETRANSMIT_S = 0.5
EXIT_OTHER = 5


def resolve(name):
    host, port = name.rsplit(":", 1)
    try:
        infos = socket.getaddrinfo(host, int(port), socket.AF_INET, socket.SOCK_DGRAM)
    except OSError:
        return None
    return infos[0][4] if infos else None


def binding_request(tx_id):
    return struct.pack("!HHI", BINDING_REQUEST, 0, MAGIC_COOKIE) + tx_id


def parse_binding_response(buf, tx_id):
    if len(buf) < 20:
        return None
    msg_type, msg_len, cookie = struct.unpack("!HHI", buf[:8])
    if msg_type != BINDING_RESPONSE or cookie != MAGIC_COOKIE or buf[8:20] != tx_id:
        return None
    end = 20 + msg_len
    if len(buf) < end:
        return None
    offset = 20
    while offset + 4 <= end:
        attr_type, attr_len = struct.unpack("!HH", buf[offset:offset + 4])
        offset += 4
        if offset + attr_len > end:
            return None
        value = buf[offset:offset + attr_len]
        offset += (attr_len + 3) & ~3
        if len(value) < 8 or value[1] != 0x01:
            continue
        port, raw_ip = struct.unpack("!HI", value[2:8])
        if attr_type == ATTR_XOR_MAPPED_ADDRESS:
            port ^= MAGIC_COOKIE >> 16
            raw_ip ^= MAGIC_COOKIE
        elif attr_type != ATTR_MAPPED_ADDRESS:
            continue
        return socket.inet_ntoa(struct.pack("!I", raw_ip)), port
    return None


def classify(mapped):
    """D1.14 over the full ip:port; mirrors NatClass::from_mapped."""
    answers = [addr for addr in mapped if addr is not None]
    if len(answers) < 2:
        return "unknown"
    if any(addr != answers[0] for addr in answers):
        return "endpoint_dependent"
    if len(answers) < len(mapped):
        return "unknown"
    return "endpoint_independent"


def probe(servers, timeout):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", 0))
    tx_ids = [os.urandom(12) for _ in servers]
    mapped: list = [None] * len(servers)
    deadline = time.monotonic() + timeout
    next_send = time.monotonic()
    try:
        while any(m is None for m, s in zip(mapped, servers) if s is not None):
            now = time.monotonic()
            if now >= deadline:
                break
            if now >= next_send:
                for index, server in enumerate(servers):
                    if server is None or mapped[index] is not None:
                        continue
                    try:
                        sock.sendto(binding_request(tx_ids[index]), server)
                    except OSError:
                        pass  # a firewall refusing outbound UDP counts as no answer
                next_send += RETRANSMIT_S
            sock.settimeout(max(0.0, min(next_send, deadline) - time.monotonic()))
            try:
                buf, sender = sock.recvfrom(512)
            except socket.timeout:
                continue
            except OSError:
                continue  # ICMP unreachable surfaces as a refused receive; keep waiting
            for index, server in enumerate(servers):
                if server == sender and mapped[index] is None:
                    addr = parse_binding_response(buf, tx_ids[index])
                    if addr is not None:
                        mapped[index] = addr
                        break
    finally:
        sock.close()
    return mapped


def main():
    parser = argparse.ArgumentParser(description="Classify this machine's NAT (D1.14).")
    parser.add_argument("--json", action="store_true", help="compact one-line JSON")
    parser.add_argument("--timeout", type=float, default=3.0, help="seconds to wait for answers")
    args = parser.parse_args()

    servers = [resolve(name) for name in DEFAULT_STUN_SERVERS]
    if all(server is None for server in servers):
        print(json.dumps({"reason": "stun_unresolved",
                          "message": "no STUN server name resolved to an IPv4 address"}))
        return EXIT_OTHER
    mapped = probe(servers, args.timeout)
    report = {
        "servers": DEFAULT_STUN_SERVERS,
        "mapped_v4": [None if addr is None else f"{addr[0]}:{addr[1]}" for addr in mapped],
        "mapping": classify(mapped),
        "udp_out": "ok" if any(addr is not None for addr in mapped) else "blocked",
    }
    print(json.dumps(report) if args.json else json.dumps(report, indent=2))
    return 0


if __name__ == "__main__":
    sys.exit(main())
