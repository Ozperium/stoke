#!/usr/bin/env python3
"""Mock OpenAI-compatible provider that counts what the gateway asks of it.

The counters are the whole point. `calls` distinguishes "Stoke refused before
spending" from "Stoke spent and then errored", which look identical from the
client's side. `stream_options_seen` proves whether Stoke asked the provider to
report token usage — you cannot bill a stream from a measurement you never
requested.

Usage: mock_counting_provider.py <port> [--no-usage] [--slow-ms N]
  --no-usage   stream without ever reporting usage, so the gateway must estimate
  --slow-ms N  pause N ms between stream frames, so several streams overlap in
               flight — which is when an in-flight spend reservation matters

  GET  /count                -> {"calls": N, "stream_options_seen": M}
  POST /v1/chat/completions  -> 1000 prompt + 1000 completion tokens,
                                streamed as SSE when the request sets stream:true
  POST /v1/messages          -> the same, in Anthropic's shape (for /v1/messages)
"""
import json
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
from socketserver import ThreadingMixIn

PORT = int(sys.argv[1])
ARGS = sys.argv[2:]
REPORT_USAGE = "--no-usage" not in ARGS
SLOW_MS = int(ARGS[ARGS.index("--slow-ms") + 1]) if "--slow-ms" in ARGS else 0

LOCK = threading.Lock()
CALLS = 0
STREAM_OPTIONS_SEEN = 0
LAST_BODY = b""

USAGE = {"prompt_tokens": 1000, "completion_tokens": 1000, "total_tokens": 2000}


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def _json(self, obj, code=200):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/count":
            self._json({"calls": CALLS, "stream_options_seen": STREAM_OPTIONS_SEEN})
        elif self.path == "/last":
            self._json({"body": LAST_BODY.decode("utf-8", errors="replace")})
        elif self.path.startswith("/api/tags") or self.path.startswith("/api/ps"):
            self._json({"models": []})
        else:
            self._json({}, 404)

    def do_POST(self):
        global CALLS, LAST_BODY, STREAM_OPTIONS_SEEN
        raw = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if any(header in self.headers for header in
               ("X-Stoke-Visitor", "X-Ozperium-Visitor", "X-Stoke-Action")):
            self._json({"error": "gateway IDs must stay private"}, 400)
            return
        if "chat/completions" not in self.path and "/v1/messages" not in self.path \
                and "/responses" not in self.path:
            self._json({}, 404)
            return
        try:
            req = json.loads(raw or b"{}")
        except ValueError:
            req = {}

        with LOCK:
            CALLS += 1
            LAST_BODY = raw
            if "stream_options" in req:
                STREAM_OPTIONS_SEEN += 1

        if "/responses" in self.path:
            self._responses_sse(req)
            return

        if "/v1/messages" in self.path:
            self._json({
                "id": "msg-1", "type": "message", "role": "assistant",
                "model": req.get("model", "mock"),
                "content": [{"type": "text", "text": "42"}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 1000, "output_tokens": 1000},
            })
            return

        if req.get("stream"):
            self._stream(req)
        else:
             # Honor --slow-ms on the non-stream path too: it pauses BEFORE the
             # reply so an in-flight spend reservation is observably open for a
             # crash probe. Without this a non-stream request completes in
             # microseconds and the hold is released long before a test can look.
            if SLOW_MS:
                time.sleep(SLOW_MS / 1000.0)
            self._json({
                "id": "mock-1", "object": "chat.completion", "created": 0,
                "model": req.get("model", "mock"),
                "choices": [{"index": 0, "finish_reason": "stop",
                             "message": {"role": "assistant", "content": "42"}}],
                "usage": USAGE,
            })

    def _responses_sse(self, req):
        """OpenAI Responses wire over SSE: the codex Messages bridge feeds this
        into ResponsesStreamTranslator, so the frames must be Responses events."""
        model = req.get("model", "mock")
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Connection", "close")
        self.end_headers()

        def frame(obj):
            payload = ("data: " + json.dumps(obj) + "\n\n").encode()
            self.wfile.write(payload)
            self.wfile.flush()

        frame({"type": "response.created", "response": {"id": "resp_mock1"}})
        frame({"type": "response.output_text.delta", "delta": "42"})
        frame({"type": "response.completed", "response": {
            "id": "resp_mock1", "model": model,
            "usage": {"input_tokens": 1000, "output_tokens": 1000},
        }})
        self.close_connection = True

    def _responses_json(self, req):
        self._json({
            "id": "resp_mock1", "object": "response", "created_at": 0,
            "status": "completed", "model": req.get("model", "mock"),
            "output": [{
                "type": "message", "id": "msg_mock1", "role": "assistant",
                "status": "completed", "name": None,
                "content": [{"type": "output_text", "text": "42", "annotations": []}],
            }],
            "usage": {"input_tokens": 1000, "output_tokens": 1000, "total_tokens": 2000},
        })

    def _stream(self, req):
        model = req.get("model", "mock")
        wants_usage = bool(req.get("stream_options", {}).get("include_usage"))
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Cache-Control", "no-cache")
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()

        def frame(obj):
            payload = ("data: " + json.dumps(obj) + "\n\n").encode()
            self.wfile.write(hex(len(payload))[2:].encode() + b"\r\n" + payload + b"\r\n")
            self.wfile.flush()

        for tok in ("4", "2"):
            if SLOW_MS:
                time.sleep(SLOW_MS / 1000.0)
            frame({"id": "mock-1", "object": "chat.completion.chunk", "created": 0,
                   "model": model,
                   "choices": [{"index": 0, "delta": {"content": tok}}],
                   "usage": None})

        # Report usage only if asked, and only if this instance is willing to.
        if wants_usage and REPORT_USAGE:
            frame({"id": "mock-1", "object": "chat.completion.chunk", "created": 0,
                   "model": model, "choices": [], "usage": USAGE})

        done = b"data: [DONE]\n\n"
        self.wfile.write(hex(len(done))[2:].encode() + b"\r\n" + done + b"\r\n")
        self.wfile.write(b"0\r\n\r\n")
        self.wfile.flush()

    def log_message(self, *args):
        pass


class Threaded(ThreadingMixIn, HTTPServer):
    daemon_threads = True


Threaded(("127.0.0.1", PORT), Handler).serve_forever()
