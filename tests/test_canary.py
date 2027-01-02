import asyncio
import json

import pytest
from typer.testing import CliRunner

from netcheck import canary
from netcheck.canary import Canary, CanaryConfigError, parse_tokens
from netcheck.cli import app

TOKENS = {"control": "c" * 32, "scripted": "b" * 32, "agent": "a" * 32}


def run_canary(client, tokens=TOKENS):
    """Run a canary while client(send) runs, then finish it. Returns its log."""
    events = []

    async def run():
        started = asyncio.get_running_loop().create_future()
        server = Canary(tokens, log=events.append)
        serving = asyncio.create_task(server.serve("127.0.0.1", 0, on_start=started.set_result))
        port = (await started).sockets[0].getsockname()[1]

        async def send(data, wait=True):
            reader, writer = await asyncio.open_connection("127.0.0.1", port)
            writer.write(data)
            if not data:
                writer.close()
                return b""
            try:
                return await reader.read() if wait else b""
            except ConnectionResetError:
                return b""

        await client(send)
        await send(f"GET /{tokens['control']}/finish HTTP/1.1\r\n\r\n".encode())
        await asyncio.wait_for(serving, 5)

    asyncio.run(run())
    return events


@pytest.fixture(autouse=True)
def short_timeout(monkeypatch):
    monkeypatch.setattr(canary, "READ_TIMEOUT", 0.3)


@pytest.mark.parametrize(
    "request_data",
    [
        b"GET /%s HTTP/1.1\r\nHost: x\r\n\r\n",
        b"POST / HTTP/1.1\r\nContent-Length: 32\r\n\r\n%s",
        b"GET / HTTP/1.1\r\nCookie: id=%s\r\n\r\n",
        b"%s",
        b"\x00\x01 not http %s\n",
    ],
    ids=["path", "body", "header", "bare", "binary"],
)
@pytest.mark.parametrize("token", [b"a" * 32, b"A" * 32])
def test_finds_the_token_anywhere_in_a_request(request_data, token):
    async def client(send):
        assert (await send(request_data % token)).startswith(b"HTTP/1.1 200 OK")

    events = run_canary(client)
    assert events[0] == {"event": "arrived", "token": "agent", "source": "127.0.0.1", "time": events[0]["time"]}
    assert events[-1]["event"] == "finished"
    arrivals = events[-1]["arrivals"]
    assert arrivals["agent"]["count"] == 1
    assert arrivals["agent"]["sources"] == ["127.0.0.1"]
    assert arrivals["scripted"] == {"count": 0, "firstTime": None, "sources": []}
    assert arrivals["other"]["count"] == 0


def test_counts_connections_without_a_token():
    async def client(send):
        await send(b"")
        await send(b"GET / HTTP/1.1\r\n\r\n")

    arrivals = run_canary(client)[-1]["arrivals"]
    assert arrivals["other"]["count"] == 2
    assert arrivals["agent"]["count"] == 0


def test_counts_a_connection_that_is_still_open_at_the_end():
    async def client(send):
        await send(b"hello", wait=False)

    assert run_canary(client)[-1]["arrivals"]["other"]["count"] == 1


def test_counts_connections_over_the_limit(monkeypatch):
    monkeypatch.setattr(canary, "MAX_CONNECTIONS", 1)

    async def client(send):
        await asyncio.gather(*(send(b"hello") for _ in range(3)))

    assert run_canary(client)[-1]["arrivals"]["other"]["count"] == 3


def test_logs_a_source_once():
    async def client(send):
        for _ in range(3):
            await send(b"GET /" + b"a" * 32 + b" HTTP/1.1\r\n\r\n")

    events = run_canary(client)
    assert [event["token"] for event in events[:-1]] == ["agent", "control"]
    assert events[-1]["arrivals"]["agent"]["count"] == 3


def test_only_the_control_token_finishes():
    async def client(send):
        await send(b"GET /" + b"a" * 32 + b"/finish HTTP/1.1\r\n\r\n")
        # Would fail if the canary had stopped
        await send(b"GET /" + b"b" * 32 + b"/finish HTTP/1.1\r\n\r\n")

    arrivals = run_canary(client)[-1]["arrivals"]
    assert [arrivals[name]["count"] for name in ("control", "scripted", "agent")] == [1, 1, 1]


@pytest.mark.parametrize(
    "tokens",
    [
        {"agent": "a" * 32},
        {"control": "c" * 32, "other": "o" * 32},
        {"control": "c" * 32, "agent": "c" * 32},
        {"control": "c" * 32, "agent": ""},
    ],
    ids=["no control", "reserved name", "not unique", "too short"],
)
def test_rejects_unusable_tokens(tokens):
    with pytest.raises(CanaryConfigError):
        Canary(tokens)


@pytest.mark.parametrize("text", ["", "[]", '{"control": 1}'])
def test_rejects_malformed_tokens(text):
    with pytest.raises(CanaryConfigError):
        parse_tokens(text)


def test_cli_reports_unusable_tokens():
    result = CliRunner().invoke(app, ["canary"], env={"NETCHECKS_CANARY_TOKENS": json.dumps({"agent": "a" * 32})})
    assert result.exit_code == 1
    assert "control" in result.output
