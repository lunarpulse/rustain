"""Reference A2A 1.0 client (Python SDK 1.4.1) driving rustain's listener (Story 26.6, slice 3).

``python v1_client.py ORIGIN``: discovers the card through ``ClientFactory.create_from_url``
(which sends ``A2A-Version: 1.0``), then sends, gets and cancels tasks, printing one JSON
object per step. The first task the host receives hangs until cancelled; later ones
complete (the Rust test scripts the host's model that way).
"""
import asyncio
import json
import sys
import uuid

import httpx
from google.protobuf.json_format import MessageToDict
from a2a.client import ClientConfig, ClientFactory
from a2a.client.card_resolver import A2ACardResolver
from a2a.helpers.proto_helpers import new_text_message
from a2a.types.a2a_pb2 import (
    CancelTaskRequest,
    GetTaskRequest,
    Role,
    SendMessageConfiguration,
    SendMessageRequest,
    TaskState,
)


def out(step, **members):
    print(json.dumps({"step": step, **members}), flush=True)


def state_name(task):
    return TaskState.Name(task.status.state)


def request(text, immediate):
    message = new_text_message(text, role=Role.ROLE_USER)
    message.message_id = str(uuid.uuid4())
    return SendMessageRequest(
        message=message,
        configuration=SendMessageConfiguration(return_immediately=immediate),
    )


async def first(stream):
    events = [event async for event in stream]
    return events


async def main(origin):
    async with httpx.AsyncClient(timeout=60) as http:
        card = await A2ACardResolver(http, origin).get_agent_card(
            http_kwargs={"headers": {"A2A-Version": "1.0"}}
        )
        out(
            "card",
            interfaces=[
                [i.protocol_binding, i.protocol_version, i.url]
                for i in card.supported_interfaces
            ],
            name=card.name,
        )
        client = await ClientFactory(
            ClientConfig(streaming=False, httpx_client=http)
        ).create_from_url(origin)

        # Task A hangs on the host until cancelled.
        events = await first(client.send_message(request("hang", True)))
        task_a = events[-1].task
        out("send-immediate", state=state_name(task_a), id=task_a.id, arms=len(events))
        got = await client.get_task(GetTaskRequest(id=task_a.id))
        out("get-before-cancel", state=state_name(got), same_id=got.id == task_a.id)
        cancelled = await client.cancel_task(CancelTaskRequest(id=task_a.id))
        out("cancel", state=state_name(cancelled), same_id=cancelled.id == task_a.id)
        got = await client.get_task(GetTaskRequest(id=task_a.id))
        out("get-after-cancel", state=state_name(got))

        # Task B: a blocking send (no returnImmediately) answers terminal.
        events = await first(client.send_message(request("finish", False)))
        task_b = events[-1].task
        out(
            "send-blocking",
            state=state_name(task_b),
            id=task_b.id,
            text=[p.text for p in task_b.status.message.parts],
        )

        # Task C: an immediate send is polled to completion.
        events = await first(client.send_message(request("finish again", True)))
        task_c = events[-1].task
        seen = [state_name(task_c)]
        for _ in range(200):
            if task_c.status.state == TaskState.TASK_STATE_COMPLETED:
                break
            await asyncio.sleep(0.05)
            task_c = await client.get_task(GetTaskRequest(id=task_c.id))
            if state_name(task_c) != seen[-1]:
                seen.append(state_name(task_c))
        out("poll-immediate", states=seen, text=[p.text for p in task_c.status.message.parts])

        # Another task id is not found, as an SDK error.
        try:
            await client.get_task(GetTaskRequest(id="no-such-task"))
            out("get-unknown", error=None)
        except Exception as error:  # noqa: BLE001
            out("get-unknown", error=type(error).__name__, text=str(error)[:200])
        await client.close()


asyncio.run(main(sys.argv[1]))
