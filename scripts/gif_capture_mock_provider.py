#!/usr/bin/env python3
"""Local loopback OpenAI-compatible mock endpoint for the Microchat GIF capture.

This only replaces the remote provider HTTP endpoint. The real provider plugin,
microproviders plugin, host HTTP capability, and chat routing all run unchanged.
"""
import json
import os
import sys
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

HOST = "127.0.0.1"
PORT = int(os.environ.get("GIF_MOCK_PORT", "18765"))
DELAY = float(os.environ.get("GIF_MOCK_DELAY", "2.8"))
LOG = os.environ.get("GIF_MOCK_LOG", "")

REPLY = (
    "Session tabs keep separate drafts and conversation history. "
    "Use Ctrl+PageUp / Ctrl+PageDown to switch, and /new to open another tab "
    "with the same provider and model."
)


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, fmt, *args):
        line = "%s - %s\n" % (self.log_date_time_string(), fmt % args)
        if LOG:
            with open(LOG, "a", encoding="utf-8") as fh:
                fh.write(line)
        else:
            sys.stderr.write(line)

    def do_POST(self):
        length = int(self.headers.get("Content-Length", "0"))
        raw = self.rfile.read(length) if length else b"{}"
        try:
            request = json.loads(raw.decode("utf-8"))
        except Exception:
            request = {}
        if LOG:
            with open(LOG, "a", encoding="utf-8") as fh:
                fh.write(
                    "request path=%s auth=%s session=%s body=%s\n"
                    % (
                        self.path,
                        self.headers.get("Authorization", ""),
                        self.headers.get("x-opencode-session", ""),
                        raw.decode("utf-8", "replace"),
                    )
                )
        if self.path != "/inference/go/openai/v1/chat/completions":
            body = json.dumps({"error": {"message": "not found"}}).encode()
            self.send_response(404)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
            return
        time.sleep(DELAY)
        model = request.get("model") or "deepseek-v4.1-flash"
        response = {
            "id": "chatcmpl-gif-session-tabs",
            "object": "chat.completion",
            "model": model,
            "choices": [
                {
                    "index": 0,
                    "message": {"role": "assistant", "content": REPLY},
                    "finish_reason": "stop",
                }
            ],
            "usage": {
                "prompt_tokens": 96,
                "completion_tokens": 34,
                "total_tokens": 130,
                "prompt_tokens_details": {"cached_tokens": 48},
                "completion_tokens_details": {"reasoning_tokens": 0},
            },
        }
        body = json.dumps(response).encode("utf-8")
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


if __name__ == "__main__":
    server = ThreadingHTTPServer((HOST, PORT), Handler)
    if LOG:
        with open(LOG, "a", encoding="utf-8") as fh:
            fh.write("listening on %s:%d delay=%.2fs\n" % (HOST, PORT, DELAY))
    try:
        server.serve_forever()
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
