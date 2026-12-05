"""Private model-free native execution-location fixture, no external services."""

import json
import os
import sys


def location():
    ancestors = []
    pid = os.getpid()
    while pid > 1 and len(ancestors) < 32:
        ancestors.append(pid)
        with open(f"/proc/{pid}/status") as stream:
            pid = next(int(line.split()[1]) for line in stream if line.startswith("PPid:"))
    return {
        "actor": os.environ.get("COCO_EXECUTOR_PROOF", "coordinator"),
        "cwd": os.getcwd(),
        "ancestors": ancestors,
    }


if len(sys.argv) == 3 and sys.argv[1] == "--hook":
    sys.stdin.read()
    with open(sys.argv[2], "a") as stream:
        stream.write(json.dumps(location()) + "\n")
    sys.exit(0)

for line in sys.stdin:
    request = json.loads(line)
    if "id" not in request:
        continue
    method = request.get("method")
    if method == "initialize":
        result = {
            "protocolVersion": request["params"]["protocolVersion"],
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "environment-probe", "version": "1"},
        }
    elif method == "tools/list":
        result = {"tools": [{
            "name": "where",
            "description": "Report this isolated fixture process's execution location",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": False},
        }]}
    elif method == "tools/call" and request["params"]["name"] == "where":
        observation = location()
        result = {"content": [{"type": "text", "text": json.dumps(observation)}], "isError": False}
    elif method == "ping":
        result = {}
    else:
        print(json.dumps({"jsonrpc": "2.0", "id": request["id"],
                          "error": {"code": -32601, "message": "unsupported fixture method"}}), flush=True)
        continue
    print(json.dumps({"jsonrpc": "2.0", "id": request["id"], "result": result}), flush=True)
