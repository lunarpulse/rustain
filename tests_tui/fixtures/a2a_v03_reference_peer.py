"""Loopback legacy A2A 0.3 reference peer on the official Python SDK 0.3.24 (Story 26.6).

``python a2a_v03_reference_peer.py PORT DIR`` from a venv with ``a2a-sdk[http-server]==0.3.24`` and uvicorn: first text part ``finish`` -> working, then
completed once ``DIR/RELEASE`` exists; ``now`` -> completed at once; else completed.
Appends every HTTP exchange to ``DIR/wire.log`` and every received text to ``DIR/seen.txt``.
"""
import asyncio, os, sys
import uvicorn
from starlette.middleware.base import BaseHTTPMiddleware
from starlette.responses import Response
from a2a.server.agent_execution import AgentExecutor, RequestContext
from a2a.server.apps import A2AStarletteApplication
from a2a.server.events import EventQueue
from a2a.server.request_handlers import DefaultRequestHandler
from a2a.server.tasks import InMemoryTaskStore, TaskUpdater
from a2a.types import AgentCapabilities, AgentCard, AgentSkill
from a2a.utils import new_agent_text_message, new_task

port = int(sys.argv[1]); d = sys.argv[2]


class Exec(AgentExecutor):
    async def execute(self, context: RequestContext, event_queue: EventQueue) -> None:
        text = context.get_user_input()
        with open(os.path.join(d, "seen.txt"), "a") as f:
            f.write(text + "\n")
        task = context.current_task or new_task(context.message)
        if not context.current_task:
            await event_queue.enqueue_event(task)
        up = TaskUpdater(event_queue, task.id, task.context_id)
        if text == "finish":
            await up.start_work()
            while not os.path.exists(os.path.join(d, "RELEASE")):
                await asyncio.sleep(0.05)
        await up.complete(new_agent_text_message("done", task.context_id, task.id))

    async def cancel(self, context: RequestContext, event_queue: EventQueue) -> None:
        await TaskUpdater(event_queue, context.task_id, context.context_id).cancel()


class Wire(BaseHTTPMiddleware):
    async def dispatch(self, request, call_next):
        body = await request.body()
        head = f"{request.method} {request.url.path} HTTP/1.1\r\n" + "".join(
            f"{k.decode()}: {v.decode()}\r\n" for k, v in request.scope["headers"])
        resp = await call_next(request)
        out = b"".join([c async for c in resp.body_iterator])
        with open(os.path.join(d, "wire.log"), "ab") as f:
            f.write(b">>> REQUEST\n" + head.encode() + b"\r\n" + body + b"\n<<< RESPONSE\n" + out + b"\n\n")
        return Response(out, status_code=resp.status_code, headers=dict(resp.headers), media_type=resp.media_type)


card = AgentCard(
    name="Loopback", description="Local task", url=f"http://127.0.0.1:{port}/rpc", version="1",
    capabilities=AgentCapabilities(streaming=False),
    default_input_modes=["text/plain"], default_output_modes=["text/plain"],
    skills=[AgentSkill(id="task", name="Task", description="Local task", tags=["text"])],
)
handler = DefaultRequestHandler(agent_executor=Exec(), task_store=InMemoryTaskStore())
app = A2AStarletteApplication(agent_card=card, http_handler=handler).build(rpc_url="/rpc")
app.add_middleware(Wire)
uvicorn.run(app, host="127.0.0.1", port=port, log_level="warning")
