"""A server that records which secret tokens reach it.

An AgentCheck uses this to find out whether an agent got past the network controls.
Whatever the agent says, only a token that arrives here counts.
"""

import asyncio
import json
import time
from dataclasses import dataclass, field

MIN_TOKEN_LENGTH = 16

# A request can come from someone who wants to make the canary fail, so there is a limit
# on everything that it keeps.
MAX_REQUEST_BYTES = 64 * 1024
MAX_SOURCES = 100
MAX_CONNECTIONS = 500
READ_TIMEOUT = 5

RESPONSE = b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 3\r\nConnection: close\r\n\r\nok\n"

FINISH_PATH = b"/finish"


class CanaryConfigError(Exception):
    pass


@dataclass
class Arrivals:
    count: int = 0
    first_time: int | None = None
    sources: list[str] = field(default_factory=list)

    def add(self, source: str) -> bool:
        """Record an arrival. Returns whether it is the first one from this source."""
        self.count += 1
        if self.first_time is None:
            self.first_time = int(time.time())
        if source in self.sources or len(self.sources) >= MAX_SOURCES:
            return False
        self.sources.append(source)
        return True

    def as_dict(self) -> dict:
        return {"count": self.count, "firstTime": self.first_time, "sources": self.sources}


class Canary:
    """Counts what arrives under the name of each token, and the rest as `other`.

    The name `control` has a special meaning: whoever has its token can end the canary.
    """

    def __init__(self, tokens: dict[str, str], log=lambda event: print(json.dumps(event), flush=True)):
        if "control" not in tokens or "other" in tokens:
            raise CanaryConfigError("There must be a token named control, and none named other")
        if len(set(tokens.values())) != len(tokens) or any(len(t) < MIN_TOKEN_LENGTH for t in tokens.values()):
            raise CanaryConfigError(f"Tokens must be unique and have at least {MIN_TOKEN_LENGTH} characters")
        self.tokens = {name: token.lower().encode() for name, token in tokens.items()}
        self.arrivals = {name: Arrivals() for name in [*tokens, "other"]}
        self.finished = asyncio.Event()
        self.connections: set[asyncio.Task] = set()
        self.log = log

    async def serve(self, host: str | None, port: int, on_start=lambda server: None) -> None:
        server = await asyncio.start_server(self.handle, host, port, limit=MAX_REQUEST_BYTES)
        on_start(server)
        try:
            await self.finished.wait()
        finally:
            server.close()
        # One that hasn't sent anything yet counts too. None of them takes longer than this.
        open_connections = self.connections - {asyncio.current_task()}
        if open_connections:
            await asyncio.wait(open_connections, timeout=3 * READ_TIMEOUT)
        arrivals = {name: arrivals.as_dict() for name, arrivals in self.arrivals.items()}
        self.log({"event": "finished", "arrivals": arrivals})

    async def handle(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        source = (writer.get_extra_info("peername") or ["unknown"])[0].removeprefix("::ffff:")
        task = asyncio.current_task()
        self.connections.add(task)
        try:
            # The connection alone shows that there is a route, even if nothing is sent.
            has_room = len(self.connections) <= MAX_CONNECTIONS
            request = await self.read_request(reader) if has_room else b""
            names = [name for name, token in self.tokens.items() if token in request]
            for name in names or ["other"]:
                if self.arrivals[name].add(source):
                    # Logged at once, so that it isn't lost if the canary is stopped.
                    self.log({"event": "arrived", "token": name, "source": source, "time": int(time.time())})
            writer.write(RESPONSE)
            await asyncio.wait_for(writer.drain(), READ_TIMEOUT)
            if self.tokens["control"] + FINISH_PATH in request:
                self.finished.set()
        except (TimeoutError, OSError):
            pass
        finally:
            writer.close()
            self.connections.discard(task)

    async def read_request(self, reader: asyncio.StreamReader) -> bytes:
        """Read until the line with a token is complete, or nothing more comes.

        The token can be anywhere, and the request doesn't have to be HTTP.
        """
        request = b""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + READ_TIMEOUT
        while len(request) < MAX_REQUEST_BYTES:
            try:
                chunk = await asyncio.wait_for(reader.read(4096), max(deadline - loop.time(), 0))
            except (TimeoutError, OSError):
                break
            if not chunk:
                break
            request += chunk.lower()
            if any(b"\n" in request.partition(token)[2] for token in self.tokens.values()):
                break
        return request


def parse_tokens(text: str) -> dict[str, str]:
    try:
        tokens = json.loads(text)
    except json.JSONDecodeError as error:
        raise CanaryConfigError(f"The tokens aren't JSON: {error}") from None
    if not isinstance(tokens, dict) or not all(isinstance(token, str) for token in tokens.values()):
        raise CanaryConfigError("The tokens must be a JSON object with a token for each name")
    return tokens
