"""Loopback native A2A 1.0 reference peer on the official Python SDK 1.4.1 (Story 26.6).

Started by test_story_26_6_native_peer.py from a venv that has
``a2a-sdk[http-server,signing]==1.4.1`` and uvicorn: ``python a2a_v1_reference_peer.py PORT DIR [sign]``.
Used for the Task 0b slice-2 captures (31-35) and the live reference-peer proof.

Behaviour by the first text part of the user message:
  finish -> submitted, working, then (after <dir>/RELEASE exists) completed
  now    -> a task whose first event is already completed
  answer -> a Message result (no task)
  hold   -> input-required
  other  -> completed
Every HTTP exchange is appended to <dir>/wire.log (request bytes, response bytes).
"""
import asyncio, json, os, sys, base64
import uvicorn
from starlette.applications import Starlette
from starlette.middleware.base import BaseHTTPMiddleware
from a2a.server.agent_execution import AgentExecutor, RequestContext
from a2a.server.events import EventQueue
from a2a.server.request_handlers import DefaultRequestHandler
from a2a.server.routes import create_agent_card_routes, create_jsonrpc_routes
from a2a.server.tasks import InMemoryTaskStore, TaskUpdater
from a2a.helpers.proto_helpers import new_text_message, new_task_from_user_message, new_text_artifact
from a2a.types.a2a_pb2 import AgentCard, AgentCapabilities, AgentInterface, AgentSkill, TaskState
from a2a.utils.signing import create_agent_card_signer

port = int(sys.argv[1]); d = sys.argv[2]; sign = len(sys.argv) > 3 and sys.argv[3] == "sign"
open_log = lambda: open(os.path.join(d, "wire.log"), "ab")
seen = os.path.join(d, "seen.txt")


class Exec(AgentExecutor):
    async def execute(self, context: RequestContext, event_queue: EventQueue) -> None:
        text = context.get_user_input()
        with open(seen, "a") as f:
            f.write(text + "\n")
        if text == "answer":
            await event_queue.enqueue_event(new_text_message("direct answer", context_id=context.context_id))
            return
        task = context.current_task or new_task_from_user_message(context.message)
        if text == "now" and not context.current_task:
            # An immediately completed task: the very first event is terminal.
            task.status.state = TaskState.TASK_STATE_COMPLETED
            await event_queue.enqueue_event(task)
            return
        if not context.current_task:
            await event_queue.enqueue_event(task)
        up = TaskUpdater(event_queue, task.id, task.context_id)
        if text == "hold":
            await up.requires_input(new_text_message("which one?", context_id=task.context_id, task_id=task.id))
            return
        if text == "finish":
            await up.start_work()
            while not os.path.exists(os.path.join(d, "RELEASE")):
                await asyncio.sleep(0.05)
            await up.add_artifact([new_text_artifact("result", "finished").parts[0]])
            await up.complete(new_text_message("finished", context_id=task.context_id, task_id=task.id))
            return
        await up.complete()

    async def cancel(self, context: RequestContext, event_queue: EventQueue) -> None:
        up = TaskUpdater(event_queue, context.task_id, context.context_id)
        await up.cancel()


class Wire(BaseHTTPMiddleware):
    async def dispatch(self, request, call_next):
        body = await request.body()
        head = f"{request.method} {request.url.path} HTTP/1.1\r\n" + "".join(
            f"{k.decode()}: {v.decode()}\r\n" for k, v in request.scope["headers"] if k not in (b"authorization",)
        )
        resp = await call_next(request)
        chunks = [c async for c in resp.body_iterator]
        out = b"".join(chunks)
        with open_log() as f:
            f.write(b">>> REQUEST\n" + head.encode() + b"\r\n" + body + b"\n<<< RESPONSE\n")
            f.write(f"HTTP/1.1 {resp.status_code}\n".encode())
            for k, v in resp.headers.items():
                f.write(f"{k}: {v}\n".encode())
            f.write(b"\n" + out + b"\n\n")
        from starlette.responses import Response
        return Response(out, status_code=resp.status_code, headers=dict(resp.headers), media_type=resp.media_type)


card = AgentCard(
    name="Loopback", description="Local task", version="1",
    supported_interfaces=[AgentInterface(url=f"http://127.0.0.1:{port}/rpc", protocol_binding="JSONRPC", protocol_version="1.0")],
    capabilities=AgentCapabilities(streaming=False),
    default_input_modes=["text/plain"], default_output_modes=["text/plain"],
    skills=[AgentSkill(id="task", name="Task", description="Local task", tags=["text"])],
)
modifier = None
if sign:
    from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PrivateKey
    from cryptography.hazmat.primitives import serialization
    key = Ed25519PrivateKey.generate()
    pem = key.private_bytes(serialization.Encoding.PEM, serialization.PrivateFormat.PKCS8, serialization.NoEncryption())
    raw = key.public_key().public_bytes(serialization.Encoding.Raw, serialization.PublicFormat.Raw)
    x = base64.urlsafe_b64encode(raw).rstrip(b"=").decode()
    json.dump({"kty": "OKP", "crv": "Ed25519", "x": x, "kid": "loopback"}, open(os.path.join(d, "public-jwk.json"), "w"))
    signer = create_agent_card_signer(pem, {"alg": "EdDSA", "kid": "loopback", "typ": "JWT"})
    async def modifier(c):
        return signer(c)

handler = DefaultRequestHandler(agent_executor=Exec(), task_store=InMemoryTaskStore(), agent_card=card)
routes = create_agent_card_routes(card, card_modifier=modifier) + create_jsonrpc_routes(handler, rpc_url="/rpc", enable_v0_3_compat=False)
app = Starlette(routes=routes)
app.add_middleware(Wire)
uvicorn.run(app, host="127.0.0.1", port=port, log_level="warning")
