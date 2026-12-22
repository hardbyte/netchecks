"""`expected: fail` must only pass on evidence that the destination is blocked."""

import errno
import http.server
import json
import socket
import threading

import dns.exception
import dns.resolver
import psycopg
import pytest
import requests
from typer.testing import CliRunner
from urllib3.exceptions import MaxRetryError, NewConnectionError, ReadTimeoutError
from urllib3.exceptions import ProxyError as Urllib3ProxyError

from netcheck.checks.outcome import Outcome, classify_connect_error, classify_http_error
from netcheck.cli import app
from netcheck.runner import run_from_config

runner = CliRunner()


@pytest.fixture(autouse=True)
def no_proxy(monkeypatch):
    monkeypatch.setenv("NO_PROXY", "*")


@pytest.fixture
def closed_port():
    # Bound but not listening, so connections are refused and nothing else can take the port.
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        yield s.getsockname()[1]


@pytest.fixture
def http_server(closed_port):
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path == "/redirect":
                self.send_response(302)
                self.send_header("Location", f"http://127.0.0.1:{closed_port}/")
            else:
                self.send_response(int(self.path.strip("/")))
            self.send_header("Content-Length", "0")
            self.end_headers()

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_port}"
    server.shutdown()
    server.server_close()


@pytest.fixture
def unresolvable(monkeypatch):
    def fail(*args, **kwargs):
        raise socket.gaierror(socket.EAI_NONAME, "Name or service not known")

    monkeypatch.setattr(socket, "getaddrinfo", fail)


def run_rule(**rule):
    config = {"assertions": [{"name": "test", "rules": [{"timeout": 2, "expected": "fail", **rule}]}]}
    return run_from_config(config, err_console=None)["assertions"][0]["results"][0]


@pytest.mark.parametrize("status_code", [200, 401, 403, 404, 500])
def test_http_response_means_not_blocked(http_server, status_code):
    result = run_rule(type="http", url=f"{http_server}/{status_code}")
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "fail"


def test_http_redirect_to_blocked_host_means_not_blocked(http_server):
    result = run_rule(type="http", url=f"{http_server}/redirect")
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "fail"


def test_http_connection_refused_is_blocked(closed_port):
    result = run_rule(type="http", url=f"http://127.0.0.1:{closed_port}/")
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_http_unresolvable_host_is_inconclusive(unresolvable):
    result = run_rule(type="http", url="http://typo.example/")
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"
    assert "Inconclusive" in result["message"]


def test_http_invalid_url_is_inconclusive():
    assert run_rule(type="http", url="example.com")["status"] == "error"


def test_http_custom_rule_is_only_inverted(http_server, closed_port):
    pattern = {"pattern": "data['status-code'] == 200"}
    assert run_rule(type="http", url=f"{http_server}/404", validate=pattern)["status"] == "pass"
    assert run_rule(type="http", url=f"{http_server}/200", validate=pattern)["status"] == "fail"
    assert run_rule(type="http", url=f"http://127.0.0.1:{closed_port}/", validate=pattern)["status"] == "pass"


def test_http_custom_rule_is_inconclusive_without_an_attempt(unresolvable):
    result = run_rule(type="http", url="http://typo.example/", validate={"pattern": "data['status-code'] == 200"})
    assert result["status"] == "error"


def test_expected_pass_is_unchanged(unresolvable):
    assert run_rule(type="http", url="http://typo.example/", expected="pass")["status"] == "fail"
    assert run_rule(type="tcp", host="typo.example", port=443, expected="pass")["status"] == "fail"


def test_tcp_connection_refused_is_blocked(closed_port):
    result = run_rule(type="tcp", host="127.0.0.1", port=closed_port)
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_tcp_connected_means_not_blocked(http_server):
    result = run_rule(type="tcp", host="127.0.0.1", port=http_server.rsplit(":", 1)[1])
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "fail"


def test_tcp_unresolvable_host_is_inconclusive(unresolvable):
    result = run_rule(type="tcp", host="typo.example", port=443)
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"


@pytest.mark.parametrize(
    ("error", "outcome"),
    [
        (TimeoutError("timed out"), Outcome.blocked),
        (PermissionError(errno.EPERM, "Operation not permitted"), Outcome.blocked),
        (OSError(errno.EHOSTUNREACH, "No route to host"), Outcome.blocked),
        (OSError(errno.ENETUNREACH, "Network is unreachable"), Outcome.blocked),
        (OSError(errno.EADDRNOTAVAIL, "Cannot assign requested address"), Outcome.inconclusive),
        (socket.gaierror(socket.EAI_AGAIN, "Temporary failure in name resolution"), Outcome.inconclusive),
    ],
)
def test_classify_connect_error(error, outcome):
    assert classify_connect_error(error) == outcome

    new_connection_error = NewConnectionError(None, "Failed to establish a new connection")
    new_connection_error.__cause__ = error
    wrapped = requests.exceptions.ConnectionError(MaxRetryError(None, "/", new_connection_error))
    assert classify_http_error(wrapped) == outcome


@pytest.mark.parametrize(
    ("reason", "outcome"),
    [
        (Urllib3ProxyError("proxy", OSError("Tunnel connection failed: 403 Forbidden")), Outcome.blocked),
        (Urllib3ProxyError("proxy", OSError("Tunnel connection failed: 502 Bad Gateway")), Outcome.inconclusive),
        (ReadTimeoutError(None, "/", "Read timed out."), Outcome.inconclusive),
    ],
)
def test_classify_http_error(reason, outcome):
    assert classify_http_error(requests.exceptions.ConnectionError(MaxRetryError(None, "/", reason))) == outcome


def test_cli_describes_blocked_reached_and_inconclusive(http_server, closed_port, monkeypatch):
    def invoke(host, port):
        result = runner.invoke(app, ["tcp", "--host", host, "--port", str(port), "--should-fail", "-v"])
        return json.loads(result.stdout)["status"], result.stderr

    status, stderr = invoke("127.0.0.1", closed_port)
    assert status == "pass"
    assert "as expected" in stderr

    status, stderr = invoke("127.0.0.1", http_server.rsplit(":", 1)[1])
    assert status == "fail"
    assert "expected to fail" in stderr

    def fail(*args, **kwargs):
        raise socket.gaierror(socket.EAI_NONAME, "Name or service not known")

    monkeypatch.setattr(socket, "getaddrinfo", fail)
    status, stderr = invoke("typo.example", 443)
    assert status == "error"
    assert "Inconclusive" in stderr

# --- dns and postgres -------------------------------------------------------
# `expected: fail` used to pass on any failure for these types, so a mistyped
# hostname or a nameserver that was down looked like a blocked destination.


@pytest.fixture
def dns_raises(monkeypatch):
    def install(error):
        class StubResolver:
            nameservers = []

            def resolve(self, *args, **kwargs):
                raise error

        monkeypatch.setattr(dns.resolver, "get_default_resolver", lambda: StubResolver())

    return install


def test_dns_nxdomain_is_blocked(dns_raises):
    dns_raises(dns.resolver.NXDOMAIN())
    result = run_rule(type="dns", host="no-such-name.example", server="127.0.0.1")
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_dns_timeout_is_blocked(dns_raises):
    dns_raises(dns.exception.Timeout())
    result = run_rule(type="dns", host="example.com", server="127.0.0.1")
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_dns_server_failure_is_inconclusive(dns_raises):
    dns_raises(dns.resolver.NoNameservers("SERVFAIL"))
    result = run_rule(type="dns", host="example.com", server="127.0.0.1")
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"
    assert "Inconclusive" in result["message"]


def test_postgres_connection_refused_is_blocked(closed_port):
    result = run_rule(
        type="postgres",
        dsn=f"postgresql://user:pass@127.0.0.1:{closed_port}/db",
        query="select 1",
    )
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_postgres_unresolvable_host_is_inconclusive(unresolvable):
    result = run_rule(
        type="postgres",
        dsn="postgresql://user:pass@typo.example:5432/db",
        query="select 1",
    )
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"


def test_postgres_denied_query_still_passes(monkeypatch):
    def deny(**kwargs):
        raise psycopg.errors.InsufficientPrivilege("permission denied for table secrets")

    monkeypatch.setattr("netcheck.checks.postgres._execute_query", deny)
    result = run_rule(
        type="postgres",
        dsn="postgresql://user:pass@127.0.0.1:5432/db",
        query="select * from secrets",
    )
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "pass"


def test_postgres_grants_failure_is_inconclusive(monkeypatch):
    def fail(*args, **kwargs):
        raise psycopg.OperationalError("connection failed")

    monkeypatch.setattr("netcheck.checks.postgres.psycopg.connect", fail)
    result = run_rule(
        type="postgres-grants",
        dsn="postgresql://user:pass@127.0.0.1:5432/db",
        rules=[{"name": "no-writes", "mode": "deny", "objects": {"type": "table"}, "privileges": ["INSERT"]}],
    )
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"
