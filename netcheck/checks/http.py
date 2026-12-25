import datetime
import json
import logging
from enum import Enum

import urllib3
from pydantic import BaseModel
from urllib3.poolmanager import PoolManager

# We disable urllib warning because we expect to be carrying out tests against hosts using self-signed
# certs etc.
urllib3.disable_warnings()


import requests
from requests.adapters import HTTPAdapter

from netcheck.checks.outcome import Outcome, classify_http_error
from netcheck.validation import NetcheckConfigError


class _SourceAddressAdapter(HTTPAdapter):
    """HTTPAdapter that binds outgoing connections to a specific source IP."""

    def __init__(self, source_address: str, **kwargs):
        self._source_address = (source_address, 0)
        super().__init__(**kwargs)

    def init_poolmanager(self, connections, maxsize, block=False, **pool_kwargs):
        pool_kwargs["source_address"] = self._source_address
        self.poolmanager = PoolManager(
            num_pools=connections, maxsize=maxsize, block=block, **pool_kwargs
        )


logger = logging.getLogger("netcheck.http")
# Larger bodies aren't kept, because results have to fit in a Kubernetes object
MAX_BODY_BYTES = 1024 * 1024
DEFAULT_HTTP_VALIDATION_RULE = """
data['status-code'] in [200, 201]
"""


class NetcheckHttpHeaderType(str, Enum):
    bearer = "bearer"


class NetcheckHttpHeaders(BaseModel):
    name: str
    value: str
    type: NetcheckHttpHeaderType | None = None


class NetcheckHttpMethod(str, Enum):
    get = "get"
    post = "post"
    patch = "patch"
    put = "put"
    delete = "delete"


# None can't mark an absent body because null is a valid JSON document.
NO_JSON_BODY = object()
JSON_BODY_METHODS = ("post", "put", "patch")


def encode_json_body(method: str, headers: dict[str, str] | None, json_body) -> bytes:
    """
    Serialize a JSON request body, checking that the method and headers are compatible with it.

    Raises:
        NetcheckConfigError: If the request can't carry this body.
    """
    if method.lower() not in JSON_BODY_METHODS:
        raise NetcheckConfigError("A 'json' request body requires the method to be post, put or patch")

    for name, value in (headers or {}).items():
        if name.lower() == "content-type":
            media_type = str(value).split(";")[0].strip().lower()
            if media_type != "application/json" and not media_type.endswith("+json"):
                raise NetcheckConfigError("A 'json' request body conflicts with the rule's non-JSON Content-Type header")

    try:
        return json.dumps(json_body, allow_nan=False, ensure_ascii=False).encode()
    except (TypeError, ValueError):
        raise NetcheckConfigError("The 'json' request body contains a value that JSON can't represent") from None


def validate_http_rule(rule: dict):
    """
    Check the request body options of an HTTP rule without sending anything.

    Raises:
        NetcheckConfigError: If the options are unsupported.
    """
    if "body" in rule:
        raise NetcheckConfigError("HTTP rules don't support 'body'. Use 'json' to send a JSON request body")
    if "json" in rule:
        encode_json_body(rule.get("method", "get"), rule.get("headers"), rule["json"])


def _read_body(response: requests.Response) -> str | None:
    """Return the body of a streamed response, or None if it is larger than MAX_BODY_BYTES."""
    content = bytearray()
    for chunk in response.iter_content(64 * 1024):
        content += chunk
        if len(content) > MAX_BODY_BYTES:
            return None
    # `text` picks the encoding, and reads the content from here once it has been consumed
    response._content = bytes(content)
    return response.text


def http_request_check(
    url,
    method: NetcheckHttpMethod = "get",
    headers: dict[str, str] | None = None,
    timeout=5,
    verify: bool = True,
    source_ip: str | None = None,
    json_body=NO_JSON_BODY,
):
    if headers is None:
        headers = {}
    encoded_body = None
    if json_body is not NO_JSON_BODY:
        encoded_body = encode_json_body(method, headers, json_body)
        if not any(name.lower() == "content-type" for name in headers):
            headers["Content-Type"] = "application/json"
    if "User-Agent" not in headers:
        headers["User-Agent"] = "netcheck"

    # This structure gets stored along with the test results
    test_spec = {
        "type": "http",
        "timeout": timeout,
        "verify-tls-cert": verify,
        "method": method,
        "headers": headers,
        "url": url,
    }
    if source_ip is not None:
        test_spec["source-ip"] = source_ip
    if encoded_body is not None:
        test_spec["json"] = json_body

    result_data = {
        "startTimestamp": datetime.datetime.now(datetime.UTC).isoformat(),
    }

    output = {"spec": test_spec, "data": result_data}

    # Prepare the arguments for requests
    requests_kwargs = {
        "timeout": test_spec["timeout"],
        "verify": test_spec["verify-tls-cert"],
        "headers": test_spec["headers"],
        "stream": True,
    }

    if encoded_body is not None:
        requests_kwargs["data"] = encoded_body

    # Recorded from a hook so that a redirect to an unreachable host still counts as reaching
    # the host that issued the redirect.
    def record_response(response, *args, **kwargs):
        result_data["outcome"] = Outcome.reached.value

    session = requests.Session()
    session.hooks["response"].append(record_response)
    if source_ip is not None:
        adapter = _SourceAddressAdapter(source_ip)
        session.mount("http://", adapter)
        session.mount("https://", adapter)

    try:
        with session.request(method, url, **requests_kwargs) as response:
            body = _read_body(response)
        result_data["status-code"] = response.status_code
        result_data["headers"] = dict(response.headers)
        if body is None:
            # Without a `body` key, a rule about the body has no answer rather than a wrong one
            result_data["body-omitted"] = f"larger than {MAX_BODY_BYTES} bytes"
        else:
            result_data["body"] = body
        response.raise_for_status()
    except Exception as e:
        logger.debug("Caught exception", exc_info=e)
        result_data["exception-type"] = e.__class__.__name__
        result_data["exception"] = str(e)
        result_data.setdefault("outcome", classify_http_error(e).value)

    result_data["endTimestamp"] = datetime.datetime.now(datetime.UTC).isoformat()

    return output
