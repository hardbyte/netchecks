"""`expected: fail` must only pass on evidence that the destination is blocked."""

import errno
import http.server
import json
import socket
import threading
from typing import ClassVar
from unittest.mock import MagicMock

import dns.exception
import dns.message
import dns.rcode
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


@pytest.fixture
def dns_raises(monkeypatch):
    def install(error):
        class StubResolver:
            nameservers: ClassVar[list] = []

            def resolve(self, *args, **kwargs):
                raise error

        monkeypatch.setattr(dns.resolver, "get_default_resolver", StubResolver)

    return install


def dns_attempts(*attempts, host="example.com"):
    """What dnspython records for each nameserver: a response with an rcode, or an exception."""
    query = dns.message.make_query(host, "A")
    errors = []
    for attempt in attempts:
        response = None
        if isinstance(attempt, dns.rcode.Rcode):
            response = dns.message.make_response(query)
            response.set_rcode(attempt)
            attempt = dns.rcode.to_text(attempt)
        errors.append(("192.0.2.53", False, 53, attempt, response))
    return query, errors


def no_nameservers(*attempts, **kwargs):
    query, errors = dns_attempts(*attempts, **kwargs)
    return dns.resolver.NoNameservers(request=query, errors=errors)


def lifetime_timeout(*attempts):
    return dns.resolver.LifetimeTimeout(timeout=1, errors=dns_attempts(*attempts)[1])


DNS_TIMEOUT = dns.exception.Timeout()


@pytest.mark.parametrize(
    ("error", "outcome", "status"),
    [
        (dns.resolver.NXDOMAIN(), "blocked", "pass"),
        (dns.exception.Timeout(), "blocked", "pass"),
        (lifetime_timeout(DNS_TIMEOUT, DNS_TIMEOUT), "blocked", "pass"),
        (lifetime_timeout(dns.rcode.SERVFAIL, DNS_TIMEOUT), "inconclusive", "error"),
        (no_nameservers(dns.rcode.REFUSED), "blocked", "pass"),
        (no_nameservers(dns.rcode.SERVFAIL), "inconclusive", "error"),
        (
            no_nameservers(dns.rcode.REFUSED, dns.rcode.SERVFAIL),
            "inconclusive",
            "error",
        ),
        # The text of the error quotes the hostname
        (
            no_nameservers(dns.rcode.SERVFAIL, host="REFUSED.example.com"),
            "inconclusive",
            "error",
        ),
        (
            no_nameservers(PermissionError(errno.EPERM, "not permitted")),
            "blocked",
            "pass",
        ),
        (
            no_nameservers(OSError(errno.EADDRNOTAVAIL, "bad source")),
            "inconclusive",
            "error",
        ),
        (dns.resolver.NoNameservers(), "inconclusive", "error"),
        (dns.resolver.NoAnswer(response=dns.message.make_query("example.com", "A")), "inconclusive", "error"),
    ],
)
def test_dns_failure(dns_raises, error, outcome, status):
    dns_raises(error)
    result = run_rule(type="dns", host="example.com")
    assert result["data"]["outcome"] == outcome
    assert result["status"] == status


def test_dns_answer_means_not_blocked(monkeypatch):
    # Too slow for the default rule, which is not the same as blocked
    data = {"response-code": "NOERROR", "A": ["192.0.2.1"], "outcome": "reached"}
    slow = {**data, "startTimestamp": "2026-01-01T00:00:00Z", "endTimestamp": "2026-01-01T00:00:20Z"}
    monkeypatch.setattr("netcheck.runner.dns_lookup_check", lambda **kwargs: {"spec": {}, "data": dict(slow)})
    result = run_rule(type="dns", host="example.com")
    assert result["status"] == "fail"
    assert "NOERROR" in result["message"]

    # The CLI passes the default rule explicitly
    result = runner.invoke(app, ["dns", "--host", "example.com", "--should-fail"])
    assert json.loads(result.stdout)["status"] == "fail"


@pytest.fixture
def query_raises(monkeypatch):
    def install(error):
        def fail(**kwargs):
            raise error

        monkeypatch.setattr("netcheck.checks.postgres._execute_query", fail)

    return install


POSTGRES_RULE = {"type": "postgres", "dsn": "postgresql://user:pass@127.0.0.1:5432/db", "query": "select 1"}


def test_postgres_connection_refused_is_blocked(closed_port):
    result = run_rule(type="postgres", dsn=f"postgresql://user:pass@127.0.0.1:{closed_port}/db", query="select 1")
    assert result["data"]["outcome"] == "blocked"
    assert result["status"] == "pass"


def test_postgres_unresolvable_host_is_inconclusive(unresolvable):
    result = run_rule(type="postgres", dsn="postgresql://user:pass@typo.example:5432/db", query="select 1")
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"


def test_postgres_denied_query_passes(query_raises):
    query_raises(psycopg.errors.InsufficientPrivilege("permission denied for table secrets"))
    result = run_rule(**POSTGRES_RULE)
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "pass"


@pytest.mark.parametrize(
    "error",
    [
        psycopg.errors.ReadOnlySqlTransaction("cannot execute INSERT in a read-only transaction"),
        psycopg.errors.UndefinedTable('relation "missing" does not exist'),
        psycopg.errors.SyntaxError('syntax error at or near "from"'),
        psycopg.errors.QueryCanceled("canceling statement due to statement timeout"),
    ],
)
@pytest.mark.parametrize("validate", [{}, {"pattern": "data.success == true"}])
def test_postgres_other_server_errors_are_inconclusive(query_raises, error, validate):
    query_raises(error)
    result = run_rule(**POSTGRES_RULE, validate=validate)
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"
    assert "the server's error" in result["message"]
    assert error.sqlstate in result["message"]


# psycopg and libpq messages, as produced by real connections
AT = 'connection to server at "db.example" (192.0.2.1), port 5432 failed: '
AT_IPV6 = 'connection to server at "db.example" (2001:db8::1), port 5432 failed: '
HINT = "\n\tIs the server running on that host and accepting TCP/IP connections?"
BAD_LOGIN = 'FATAL:  password authentication failed for user "probe"'
SEVERAL = "\nMultiple connection attempts failed. All failures were:\n"


@pytest.mark.parametrize(
    ("message", "outcome"),
    [
        (f"connection failed: {AT}Connection refused{HINT}", "blocked"),
        (f"connection failed: {AT}Connection refused (0x0000274D/10061){HINT}", "blocked"),
        (f"connection failed: {AT}No route to host{HINT}", "blocked"),
        (f"connection is bad: {AT}Network is unreachable{HINT}", "blocked"),
        (f"connection is bad: {AT}Permission denied{HINT}", "blocked"),
        ("connection timeout expired", "blocked"),
        (f"connection failed: {AT}{BAD_LOGIN}", "inconclusive"),
        (f'connection failed: {AT}FATAL:  database "connection refused" does not exist', "inconclusive"),
        (f"connection failed: {AT}server closed the connection unexpectedly", "inconclusive"),
        ('connection is bad: connection to server on socket "/s" failed: Permission denied', "inconclusive"),
        ("connection is bad: no error details available", "inconclusive"),
        # Several addresses, of which one answered
        (
            (
                f"connection failed: {AT}{BAD_LOGIN}{SEVERAL}"
                f"- host: 'db.example': connection is bad: {AT_IPV6}Network is unreachable{HINT}\n"
                f"- host: 'db.example': connection failed: {AT}{BAD_LOGIN}"
            ),
            "inconclusive",
        ),
        (
            (
                f"connection timeout expired{SEVERAL}"
                f"- host: 'db.example': connection is bad: {AT_IPV6}Network is unreachable{HINT}\n"
                "- host: 'db.example': connection timeout expired"
            ),
            "blocked",
        ),
    ],
)
def test_postgres_connection_error(query_raises, message, outcome):
    query_raises(psycopg.OperationalError(message))
    result = run_rule(**POSTGRES_RULE)
    assert result["data"]["outcome"] == outcome
    assert result["status"] == ("pass" if outcome == "blocked" else "error")
    assert ("the server's error" in result.get("message", "")) == ("FATAL" in message)


def test_postgres_grants_failure_is_inconclusive(closed_port):
    result = run_rule(
        type="postgres-grants",
        dsn=f"postgresql://user:pass@127.0.0.1:{closed_port}/db",
        rules=[{"name": "no-writes", "mode": "deny", "objects": {"type": "table"}, "privileges": ["INSERT"]}],
    )
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"


def test_postgres_grants_violation_still_passes(monkeypatch):
    monkeypatch.setattr("netcheck.checks.postgres.psycopg.connect", MagicMock())
    monkeypatch.setattr("netcheck.checks.postgres._evaluate_grant_rule", lambda *args: [{"rule": "r"}])
    result = run_rule(type="postgres-grants", dsn="postgresql://", rules=[{"name": "r"}])
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "pass"


@pytest.fixture
def attempts(monkeypatch):
    """Let each tcp check take its outcome from a list, and record the waits in between."""
    outcomes, events = [], []

    def check(host, port, **kwargs):
        outcome = outcomes.pop(0)
        events.append(host)
        data = {"connected": outcome == "reached", "outcome": outcome, "error": None}
        return {"spec": {"type": "tcp", "host": host, "port": port}, "data": data}

    monkeypatch.setattr("netcheck.runner.tcp_check", check)
    monkeypatch.setattr("netcheck.runner.time.sleep", events.append)
    return outcomes, events


def run_rules(rules, **kwargs):
    rules = [{"name": rule["host"], "type": "tcp", "port": 1, **rule} for rule in rules]
    config = {"assertions": [{"name": "test", "rules": rules}]}
    return run_from_config(config, err_console=None, **kwargs)["assertions"][0]["results"]


@pytest.mark.parametrize(
    "second,status", [("blocked", "pass"), ("reached", "fail"), ("inconclusive", "error")], ids=lambda value: value
)
def test_second_attempt_decides_whether_a_destination_is_blocked(attempts, second, status):
    outcomes, events = attempts
    outcomes += ["blocked", second]
    [result] = run_rules([{"host": "a", "expected": "fail"}], recheck_delay=9)
    assert events == ["a", 9, "a"]
    assert (result["status"], result["data"]["outcome"], result["data"]["attempts"]) == (status, second, 2)


def test_only_checks_that_passed_because_they_were_blocked_are_repeated(attempts):
    outcomes, events = attempts
    outcomes += ["blocked", "reached", "blocked", "blocked", "blocked", "reached"]
    results = run_rules(
        [
            {"host": "should-be-reached"},
            {"host": "reached", "expected": "fail"},
            {"host": "blocked", "expected": "fail"},
            {"host": "pattern", "validate": {"pattern": "data.outcome == 'blocked'"}},
        ],
        recheck_delay=9,
    )
    assert events == ["should-be-reached", "reached", "blocked", "pattern", 9, "blocked", "pattern"]
    assert [result["name"] for result in results] == ["should-be-reached", "reached", "blocked", "pattern"]
    assert [result["status"] for result in results] == ["fail", "fail", "pass", "fail"]


def test_checks_are_not_repeated_by_default(attempts):
    outcomes, events = attempts
    outcomes += ["blocked"]
    [result] = run_rules([{"host": "a", "expected": "fail"}])
    assert events == ["a"]
    assert "attempts" not in result["data"]


def test_access_that_is_set_up_late_is_not_blocked(tmp_path):
    with socket.socket() as server:
        server.bind(("127.0.0.1", 0))
        rule = {"name": "late", "type": "tcp", "host": "127.0.0.1", "port": server.getsockname()[1], "expected": "fail"}
        config = tmp_path / "config.json"
        config.write_text(json.dumps({"assertions": [{"name": "test", "rules": [rule]}]}))
        timer = threading.Timer(0.5, server.listen)
        timer.start()
        result = runner.invoke(app, ["run", "--config", str(config)], env={"NETCHECK_RECHECK_DELAY": "2"})
        timer.join()
    [result] = json.loads(result.stdout)["assertions"][0]["results"]
    assert result["status"] == "fail"
