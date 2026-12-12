#!/usr/bin/env python3
"""Stdlib mock of an OpenAI-compatible audio provider for scripts/smoke_audio.sh.

Privacy contract for the smoke: this mock never writes request content to
disk. It keeps a request counter and digest-only metadata of the last request
in memory, served at GET /_stats.

Behaviour is selected by the multipart `model` value:
  stt-400   -> 400 with an OpenAI error whose message quotes the transcript
  stt-500   -> 500 whose body quotes the transcript
  stt-slow  -> sleeps SLOW_SECS, then answers normally
  otherwise -> JSON transcript (or SSE when stream=true) with token usage
POST /v1/audio/speech streams audio/mpeg chunks.
POST /v1/chat/completions and /v1/responses answer a fixed text reply; they are
counted under "text" only, so audio request counts stay exact.
"""
import hashlib
import json
import os
import re
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PHRASE = os.environ.get("MOCK_PHRASE", "PRIVATE-TRANSCRIPT-PHRASE")
SLOW_SECS = float(os.environ.get("SLOW_SECS", "4"))
LOCK = threading.Lock()
STATS = {"count": 0, "transcriptions": 0, "speech": 0, "text": 0, "text_models": [], "last": None}


def parse_multipart(body, content_type):
    match = re.search(r'boundary="?([^";]+)"?', content_type or "")
    if not match:
        return {}
    delimiter = b"--" + match.group(1).encode()
    fields = {}
    for chunk in body.split(delimiter)[1:]:
        if chunk.startswith(b"--"):
            break
        chunk = chunk[2:] if chunk.startswith(b"\r\n") else chunk
        head, _, data = chunk.partition(b"\r\n\r\n")
        data = data[:-2] if data.endswith(b"\r\n") else data
        headers = head.decode("utf-8", "replace")
        name = re.search(r'name="([^"]*)"', headers)
        filename = re.search(r'filename="([^"]*)"', headers)
        ctype = re.search(r"(?im)^content-type:\s*(.+)$", headers)
        if name:
            fields[name.group(1)] = {
                "data": data,
                "filename": filename.group(1) if filename else None,
                "content_type": ctype.group(1).strip() if ctype else None,
            }
    return fields


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.0"

    def log_message(self, format, *args):
        del format, args

    def _json(self, status, payload, ctype="application/json"):
        data = payload if isinstance(payload, bytes) else json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", ctype)
        self.send_header("content-length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_GET(self):
        if self.path == "/_stats":
            with LOCK:
                self._json(200, STATS)
            return
        self._json(200, {"status": "ok"})

    def do_POST(self):
        length = int(self.headers.get("content-length", "0"))
        body = self.rfile.read(length)
        if self.path == "/_reset":
            with LOCK:
                STATS.update({"count": 0, "transcriptions": 0, "speech": 0, "last": None})
            self._json(200, {"ok": True})
            return
        if self.path.endswith("/chat/completions") or self.path.endswith("/responses"):
            return self.text(body)
        with LOCK:
            STATS["count"] += 1
        if self.path.endswith("/audio/speech"):
            return self.speech(body)
        if not self.path.endswith("/audio/transcriptions"):
            self._json(404, {"error": {"type": "invalid_request_error", "code": "not_found"}})
            return
        fields = parse_multipart(body, self.headers.get("content-type"))
        value = lambda name: fields.get(name, {}).get("data", b"").decode("utf-8", "replace")
        file_part = fields.get("file", {})
        with LOCK:
            STATS["transcriptions"] += 1
            STATS["last"] = {
                "path": self.path,
                "authorization": self.headers.get("authorization"),
                "content_type": self.headers.get("content-type"),
                "body_sha256": hashlib.sha256(body).hexdigest(),
                "body_len": len(body),
                "file_sha256": hashlib.sha256(file_part.get("data", b"")).hexdigest(),
                "file_len": len(file_part.get("data", b"")),
                "filename": file_part.get("filename"),
                "file_content_type": file_part.get("content_type"),
                "model": value("model"),
                "language": value("language"),
                "response_format": value("response_format"),
                "stream": value("stream"),
                "fields": sorted(fields),
            }
        model = value("model")
        if model == "stt-slow":
            time.sleep(SLOW_SECS)
        if model == "stt-400":
            self._json(400, {"error": {"type": "invalid_request_error", "code": "audio_too_short",
                                       "message": f"provider quoted the user: {PHRASE}"}})
            return
        if model == "stt-500":
            self._json(500, f"internal failure near {PHRASE}".encode(), "text/plain")
            return
        usage = {"type": "tokens", "input_tokens": 120,
                 "input_token_details": {"audio_tokens": 100, "text_tokens": 20}, "output_tokens": 12}
        if value("stream") == "true":
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            events = [
                {"type": "transcript.text.delta", "delta": "one "},
                {"type": "transcript.text.delta", "delta": "two "},
                {"type": "transcript.text.done", "text": f"one two {PHRASE}", "usage": usage},
            ]
            for event in events:
                time.sleep(0.4)
                self.wfile.write(f"event: {event['type']}\ndata: {json.dumps(event)}\n\n".encode())
                self.wfile.flush()
            return
        self._json(200, {"text": f"Transkrypcja {PHRASE}", "usage": usage})

    def text(self, body):
        payload = json.loads(body or b"{}")
        model = payload.get("model")
        with LOCK:
            STATS["text"] += 1
            STATS["text_models"].append(model)
        if self.path.endswith("/responses"):
            self._json(200, {"id": "resp_mock", "object": "response", "status": "completed", "model": model,
                             "output": [{"type": "message", "id": "msg_mock", "role": "assistant", "status": "completed",
                                         "content": [{"type": "output_text", "text": "text-ok", "annotations": []}]}],
                             "usage": {"input_tokens": 5, "output_tokens": 2, "total_tokens": 7}})
            return
        self._json(200, {"id": "chatcmpl-mock", "object": "chat.completion", "created": 0, "model": model,
                         "choices": [{"index": 0, "message": {"role": "assistant", "content": "text-ok"},
                                      "finish_reason": "stop"}],
                         "usage": {"prompt_tokens": 5, "completion_tokens": 2, "total_tokens": 7}})

    def speech(self, body):
        payload = json.loads(body or b"{}")
        with LOCK:
            STATS["speech"] += 1
            STATS["last"] = {"path": self.path, "authorization": self.headers.get("authorization"),
                             "model": payload.get("model"), "voice": payload.get("voice"),
                             "input_len": len(payload.get("input") or "")}
        self.send_response(200)
        self.send_header("content-type", "audio/mpeg")
        self.end_headers()
        for chunk in (b"ID3", b"-frame-1", b"-frame-2"):
            time.sleep(0.2)
            self.wfile.write(chunk)
            self.wfile.flush()


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), Handler).serve_forever()
