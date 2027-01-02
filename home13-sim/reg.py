import json, socket, sys
# reg.py <socket> register <id> <path> | list
path, what, *rest = sys.argv[1:]
s = socket.socket(socket.AF_UNIX); s.settimeout(20); s.connect(path); f = s.makefile("rw")
def ask(request):
    f.write(json.dumps(request) + "\n"); f.flush()
    return json.loads(f.readline())
print(ask({"type": "handshake", "version": 6}).get("type"))
if what == "register":
    print(ask({"type": "registerWorkspace", "workspaceId": rest[0], "repoRoot": rest[1]}))
else:
    a = ask({"type": "listSessionSummaries"}); print(json.dumps(a)[:3000])
