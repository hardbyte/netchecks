"""`expected: fail` must only pass on evidence that the destination is blocked."""

import errno
import http.server
import json
import socket
import threading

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
