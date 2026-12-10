"""Loopback-only Responses fixture: two known turns on the source, none on the target."""

import json
import sys
from http.server import BaseHTTPRequestHandler, HTTPServer

MODEL = "gpt-6.2-sol"
REPLIES = (
    ("Two host source turn one", "Two-host original answer one."),
    ("Two host source turn two", "Two-host original answer two."),
)
pending = list(REPLIES) if sys.argv[1] == "source" else []


class Provider(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def reject(self):
        print("UNEXPECTED_REQUEST", flush=True)
        self.close_connection = True
        self.send_error(409)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        if self.path != "/v1/responses" or not 0 < length <= 2 * 1024 * 1024 or not pending:
            self.reject()
            return
        request = json.loads(self.rfile.read(length))
        prompt, answer = pending[0]
        if request.get("model") != MODEL or not any(
            item.get("type") == "message"
            and item.get("role") == "user"
            and any(part.get("text") == prompt for part in item.get("content", []))
            for item in request.get("input", [])
        ):
            self.reject()
            return

        pending.pop(0)
        print("SCRIPTED_REQUEST", flush=True)
        response = f"response-{len(pending)}"
        item = {
            "type": "message",
            "role": "assistant",
            "status": "completed",
            "id": f"item-{response}",
            "content": [{"type": "output_text", "text": answer, "annotations": []}],
        }
        events = [
            ("response.created", {"response": {"id": response, "status": "in_progress", "output": []}}),
            ("response.output_item.added", {"item": item, "output_index": 0}),
            ("response.output_item.done", {"item": item, "output_index": 0}),
            ("response.completed", {"response": {"id": response, "status": "completed",
                "output": [item], "usage": {"input_tokens": 10, "output_tokens": 5, "total_tokens": 15}}}),
        ]
        body = "".join(
            f"event: {name}\ndata: {json.dumps({'type': name, **data})}\n\n" for name, data in events
        ).encode()
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(body)


HTTPServer(("127.0.0.1", 18290), Provider).serve_forever()
