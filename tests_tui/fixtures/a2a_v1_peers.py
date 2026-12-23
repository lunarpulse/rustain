"""Native A2A 1.0 peers for the 26.6 PTY proofs.

``StandInPeer`` is a stdlib server that answers with the shapes retained in
``tests/fixtures/a2a-v1-capture-2026-12-17`` (it is not the SDK). It exists so the
PTY lane has a hermetic native peer, and to build the one thing a reference SDK
cannot be made to do: a *lying hybrid* card whose native interface refuses the
version while its legacy interface would accept the work.

``ReferencePeer`` starts the real official Python SDK peer
(``a2a_v1_reference_peer.py``) from a caller-supplied interpreter.

Both write the same observable record: ``requests`` (method, path, headers, body).
"""

from __future__ import annotations

import json
import socket
import subprocess
import threading
import time
import uuid
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

HERE = Path(__file__).resolve().parent


def free_port() -> int:
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


class StandInPeer:
    """kind ``native``: one native endpoint at ``/rpc``.

    kind ``lying-hybrid``: the card offers JSONRPC 1.0 at ``/native`` and JSONRPC
    0.3 at ``/legacy``; ``/native`` answers every request with the VERSION error,
    ``/legacy`` would complete the work.
    """

    def __init__(self, kind: str, workdir: Path):
        self.kind = kind
        self.workdir = workdir
        self.release = workdir / "RELEASE"
        self.requests: list[dict] = []
        self.lock = threading.Lock()
        self.tasks: dict[str, str] = {}
        owner = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                owner.record(self, "")
                if self.path == "/.well-known/agent-card.json":
                    owner.reply(self, 200, owner.card())
                else:
                    owner.reply(self, 404, {})

            def do_POST(self):
                body = self.rfile.read(int(self.headers.get("Content-Length", "0"))).decode()
                owner.record(self, body)
                try:
                    request = json.loads(body)
                except ValueError:
                    owner.reply(self, 400, {})
                    return
                owner.reply(self, 200, owner.rpc(self.path, request))

            def log_message(self, *_):
                pass

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        self.origin = f"http://127.0.0.1:{self.port}"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()

    # -- recording ---------------------------------------------------------
    def record(self, handler, body: str) -> None:
        with self.lock:
            self.requests.append({
                "method": handler.command,
                "path": handler.path,
                "headers": {k.lower(): v for k, v in handler.headers.items()},
                "body": body,
            })

    def rpc_calls(self, method: str, path: str | None = None) -> list[dict]:
        with self.lock:
            found = []
            for request in self.requests:
                if request["method"] != "POST" or (path and request["path"] != path):
                    continue
                try:
                    body = json.loads(request["body"])
                except ValueError:
                    continue
                if body.get("method") == method:
                    found.append({**request, "json": body})
            return found

    def posts(self, path: str | None = None) -> list[dict]:
        with self.lock:
            return [r for r in self.requests if r["method"] == "POST" and (not path or r["path"] == path)]

    def texts_received(self) -> list[str]:
        out = []
        for call in self.rpc_calls("SendMessage") + self.rpc_calls("message/send"):
            message = call["json"]["params"]["message"]
            out.extend(part.get("text", "") for part in message.get("parts", []))
        return out

    # -- shapes (captures 01, 03-06, 11, 14-15, 29) -------------------------
    def card(self) -> dict:
        interfaces = [{"url": f"{self.origin}/rpc", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"}]
        if self.kind == "lying-hybrid":
            interfaces = [
                {"url": f"{self.origin}/native", "protocolBinding": "JSONRPC", "protocolVersion": "1.0"},
                {"url": f"{self.origin}/legacy", "protocolBinding": "JSONRPC", "protocolVersion": "0.3"},
            ]
        return {
            "name": "Loopback", "description": "Local task", "version": "1",
            "supportedInterfaces": interfaces,
            "capabilities": {"streaming": False},
            "defaultInputModes": ["text/plain"], "defaultOutputModes": ["text/plain"],
            "skills": [{"id": "task", "name": "Task", "description": "Local task", "tags": ["text"]}],
        }

    def reply(self, handler, status: int, payload) -> None:
        data = json.dumps(payload).encode()
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(data)))
        handler.end_headers()
        handler.wfile.write(data)

    def task(self, task_id: str, state: str) -> dict:
        return {"id": task_id, "contextId": "ctx-" + task_id[:8], "status": {"state": state}}

    def rpc(self, path: str, request: dict) -> dict:
        rid = request.get("id")
        method = request.get("method")
        if self.kind == "lying-hybrid" and path == "/native":
            return {"jsonrpc": "2.0", "id": rid, "error": {
                "code": -32009, "message": "A2A version '1.0' is not supported by this handler.",
                "data": [{"@type": "type.googleapis.com/google.rpc.ErrorInfo",
                          "reason": "VERSION_NOT_SUPPORTED", "domain": "a2a-protocol.org", "metadata": {}}]}}
        if self.kind == "lying-hybrid" and path == "/legacy":
            return {"jsonrpc": "2.0", "id": rid, "result": {
                "kind": "task", "id": "legacy-task", "status": {"state": "completed"}}}
        if method == "SendMessage":
            message = request["params"]["message"]
            text = "".join(part.get("text", "") for part in message.get("parts", []))
            if text == "answer":
                return {"jsonrpc": "2.0", "id": rid, "result": {"message": {
                    "messageId": "reply", "role": "ROLE_AGENT", "parts": [{"text": "answer"}]}}}
            task_id = str(uuid.uuid4())
            self.tasks[task_id] = text
            first = "TASK_STATE_COMPLETED" if text == "now" else "TASK_STATE_SUBMITTED"
            return {"jsonrpc": "2.0", "id": rid, "result": {"task": self.task(task_id, first)}}
        if method in ("GetTask", "CancelTask"):
            task_id = request["params"]["id"]
            if task_id not in self.tasks:
                return {"jsonrpc": "2.0", "id": rid, "error": {"code": -32001, "message": "Task not found"}}
            if method == "CancelTask":
                return {"jsonrpc": "2.0", "id": rid, "result": self.task(task_id, "TASK_STATE_CANCELED")}
            done = self.tasks[task_id] == "now" or self.release.exists()
            return {"jsonrpc": "2.0", "id": rid, "result": self.task(
                task_id, "TASK_STATE_COMPLETED" if done else "TASK_STATE_WORKING")}
        return {"jsonrpc": "2.0", "id": rid, "error": {"code": -32601, "message": "Method not found"}}

    def close(self) -> None:
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


class ReferencePeer:
    """The official SDK peer, a subprocess of ``python`` (an interpreter whose
    environment has ``a2a-sdk[http-server,signing]==1.4.1``; for
    ``script="a2a_v03_reference_peer.py"``, ``a2a-sdk[http-server]==0.3.24``)."""

    def __init__(self, python: str, workdir: Path, sign: bool, script: str = "a2a_v1_reference_peer.py"):
        self.workdir = workdir
        self.release = workdir / "RELEASE"
        self.port = free_port()
        self.origin = f"http://127.0.0.1:{self.port}"
        args = [python, str(HERE / script), str(self.port), str(workdir)]
        if sign:
            args.append("sign")
        self.log = (workdir / "server.out").open("w")
        self.process = subprocess.Popen(args, stdout=self.log, stderr=subprocess.STDOUT)
        deadline = time.monotonic() + 30
        while True:
            try:
                socket.create_connection(("127.0.0.1", self.port), timeout=0.5).close()
                break
            except OSError:
                assert self.process.poll() is None, (workdir / "server.out").read_text()
                assert time.monotonic() < deadline, "reference peer did not start"
                time.sleep(0.1)

    @property
    def wire(self) -> str:
        path = self.workdir / "wire.log"
        return path.read_text(errors="replace") if path.exists() else ""

    def texts_received(self) -> list[str]:
        path = self.workdir / "seen.txt"
        return path.read_text().splitlines() if path.exists() else []

    def pin(self) -> dict:
        jwk = json.loads((self.workdir / "public-jwk.json").read_text())
        return {"alg": "EdDSA", "x": jwk["x"], "kid": jwk["kid"]}

    def close(self) -> None:
        self.process.terminate()
        try:
            self.process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            self.process.kill()
            self.process.wait()
        self.log.close()
