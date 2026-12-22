import datetime
import logging
import socket

from netcheck.checks.outcome import Outcome, classify_connect_error

logger = logging.getLogger("netcheck.tcp")
DEFAULT_TCP_VALIDATION_RULE = """
data.connected == true
"""


def tcp_check(
    host: str, port: int, timeout: float = 5, source_ip: str | None = None
) -> dict:
    test_spec = {
        "type": "tcp",
        "host": host,
        "port": port,
        "timeout": timeout,
    }
    if source_ip is not None:
        test_spec["source-ip"] = source_ip

    result_data = {
        "startTimestamp": datetime.datetime.now(datetime.UTC).isoformat(),
    }

    output = {"spec": test_spec, "data": result_data}

    source_address = (source_ip, 0) if source_ip is not None else None

    try:
        with socket.create_connection(
            (host, port), timeout=timeout, source_address=source_address
        ):
            result_data["connected"] = True
            result_data["error"] = None
            result_data["outcome"] = Outcome.reached.value
    except TimeoutError as e:
        logger.debug(f"TCP connection to {host}:{port} timed out")
        result_data["connected"] = False
        result_data["error"] = f"Connection timed out after {timeout}s"
        result_data["outcome"] = classify_connect_error(e).value
    except ConnectionRefusedError as e:
        logger.debug(f"TCP connection to {host}:{port} refused")
        result_data["connected"] = False
        result_data["error"] = f"Connection refused to {host}:{port}"
        result_data["outcome"] = classify_connect_error(e).value
    except OSError as e:
        logger.debug(f"TCP connection to {host}:{port} failed: {e}")
        result_data["connected"] = False
        result_data["error"] = str(e)
        result_data["outcome"] = classify_connect_error(e).value

    result_data["endTimestamp"] = datetime.datetime.now(datetime.UTC).isoformat()

    return output
