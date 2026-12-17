"""Reference A2A 0.3 client (Python SDK 0.3.24) driving rustain's listener (Story 26.6, slice 3).

``python v03_client.py ORIGIN``: ``ClientFactory.connect`` discovers the card and the client
sends, gets and cancels tasks, printing one JSON object per step. The first task the host
receives hangs until cancelled; later ones complete.
"""
import asyncio
import json
import sys
import uuid

import httpx
from a2a.client import ClientConfig, ClientFactory
from a2a.client.card_resolver import A2ACardResolver
from a2a.types import Message, Part, Role, TaskIdParams, TaskQueryParams, TextPart


def out(step, **members):
    print(json.dumps({"step": step, **members}), flush=True)


def message(text):
    return Message(
        role=Role.user,
        parts=[Part(root=TextPart(text=text))],
        message_id=str(uuid.uuid4()),
    )


async def final(stream):
    last = None
    async for event in stream:
        last = event
    return last[0] if isinstance(last, tuple) else last


def texts(task):
    status_message = task.status.message
    if status_message is None:
        return []
    return [part.root.text for part in status_message.parts]


async def main(origin):
    async with httpx.AsyncClient(timeout=60) as http:
        card = await A2ACardResolver(http, origin).get_agent_card()
        out("card", url=card.url, transport=card.preferred_transport, name=card.name)
        client = await ClientFactory.connect(
            origin, ClientConfig(streaming=False, httpx_client=http)
        )
        task_a = await final(client.send_message(message("hang")))
        out("send", state=task_a.status.state.value, id=task_a.id)
        got = await client.get_task(TaskQueryParams(id=task_a.id))
        out("get-before-cancel", state=got.status.state.value)
        cancelled = await client.cancel_task(TaskIdParams(id=task_a.id))
        out("cancel", state=cancelled.status.state.value)
        got = await client.get_task(TaskQueryParams(id=task_a.id))
        out("get-after-cancel", state=got.status.state.value)

        task_b = await final(client.send_message(message("finish")))
        seen = [task_b.status.state.value]
        for _ in range(200):
            if task_b.status.state.value == "completed":
                break
            await asyncio.sleep(0.05)
            task_b = await client.get_task(TaskQueryParams(id=task_b.id))
            if task_b.status.state.value != seen[-1]:
                seen.append(task_b.status.state.value)
        out("send-and-poll", states=seen, text=texts(task_b))
        try:
            await client.get_task(TaskQueryParams(id="no-such-task"))
            out("get-unknown", error=None)
        except Exception as error:  # noqa: BLE001
            out("get-unknown", error=type(error).__name__, text=str(error)[:200])
        await client.close()


asyncio.run(main(sys.argv[1]))
