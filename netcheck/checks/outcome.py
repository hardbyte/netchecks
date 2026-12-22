"""Classify what a connection attempt tells us about the path to its destination.

"The check did not succeed" is not evidence that traffic is blocked: a mistyped hostname
fails too. Probes record one of these outcomes so that `expected: fail` rules only pass
when a connection was actually attempted and prevented.
"""

import errno
import socket
import ssl
from collections.abc import Iterator
from enum import Enum

from urllib3.exceptions import ConnectTimeoutError, NewConnectionError


class Outcome(str, Enum):
    # The destination was reached, whatever it replied.
    reached = "reached"
    # A connection was attempted and could not be established.
    blocked = "blocked"
    # The attempt says nothing reliable about whether the destination is reachable.
    inconclusive = "inconclusive"


_BLOCKED_ERRNOS = {
    errno.EHOSTUNREACH,
    errno.ENETUNREACH,
    errno.ECONNRESET,
}


def classify_connect_error(error: OSError) -> Outcome:
    """Classify an error raised while establishing a TCP connection."""
    if isinstance(error, socket.gaierror):
        return Outcome.inconclusive
    # PermissionError is how a local firewall or eBPF policy rejects connect().
    if isinstance(error, TimeoutError | ConnectionRefusedError | PermissionError):
        return Outcome.blocked
    if error.errno in _BLOCKED_ERRNOS:
        return Outcome.blocked
    return Outcome.inconclusive


def classify_http_error(error: Exception) -> Outcome:
    """Classify an error raised by an HTTP request that never received a response."""
    for cause in _causes(error):
        if isinstance(cause, ssl.SSLCertVerificationError):
            # The peer presented a certificate, so the connection was established.
            return Outcome.reached
        # NameResolutionError is a NewConnectionError caused by a gaierror, which
        # classify_connect_error treats as inconclusive.
        if isinstance(cause, NewConnectionError):
            if isinstance(cause.__cause__, OSError):
                return classify_connect_error(cause.__cause__)
            return Outcome.inconclusive
        if isinstance(cause, ConnectTimeoutError):
            return Outcome.blocked
        if isinstance(cause, OSError) and str(cause).startswith("Tunnel connection failed: 403"):
            # An egress proxy refused to open a tunnel to the destination.
            return Outcome.blocked
    # Includes read timeouts and resets after connecting. A transparent proxy accepts every
    # connection, so these cannot be attributed to either the destination or a policy.
    return Outcome.inconclusive


def _causes(error: BaseException) -> Iterator[BaseException]:
    """Yield an exception and the ones it wraps, outermost first."""
    pending = [error]
    seen = set()
    while pending:
        current = pending.pop(0)
        if id(current) in seen:
            continue
        seen.add(id(current))
        yield current
        # requests and urllib3 wrap errors in `args`, `reason` and `original_error`
        # as well as in the standard `__cause__`.
        wrapped = [
            *current.args,
            getattr(current, "reason", None),
            getattr(current, "original_error", None),
            current.__cause__,
        ]
        pending.extend(item for item in wrapped if isinstance(item, BaseException))
