#!/usr/bin/env python3
"""Stands in for the program of a Claude Code harness: fake_harness.py <log.jsonl> [arguments].

Writes down its pid and the size and SHA-256 of every image its prompt names. A prompt with PSLHOLD
is never answered, so the turn runs until it is stopped; one with PSLSLOW<n> is answered after n
seconds; one with PSLLOSE ends without an answer; any other gets the hashes back.
"""
import hashlib
import json
import os
import re
import sys
import threading

prompt = sys.stdin.buffer.read().decode("utf-8", "replace")
images = []
for path in re.findall(r"[^\s`'\"]*ferryx-turn-images-[^\s`'\"]*?image-\d+\.\w+", prompt):
    with open(path, "rb") as file:
        data = file.read()
    images.append({"path": path, "size": len(data), "sha256": hashlib.sha256(data).hexdigest()})
with open(sys.argv[1], "a", encoding="utf-8") as log:
    log.write(json.dumps({"pid": os.getpid(), "images": images, "hold": "PSLHOLD" in prompt}) + "\n")
if "PSLHOLD" in prompt:
    threading.Event().wait()
slow = re.search(r"PSLSLOW(\d+)", prompt)
if slow:
    threading.Event().wait(int(slow.group(1)))
if "PSLLOSE" in prompt:
    sys.exit(1)
print("PSLREPLY " + " ".join(image["sha256"] for image in images))
