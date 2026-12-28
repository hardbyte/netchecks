"""Values from a Secret, and other credentials, must not appear in results."""

import http.server
import json
import threading
from urllib.parse import quote

import pytest

from netcheck.checks.http import MAX_BODY_BYTES
from netcheck.redaction import Redactor, credentials_of_rule
from netcheck.runner import run_from_config

SECRET = 'S3cr3t/ab"cd&42'


@pytest.fixture(autouse=True)
def no_proxy(monkeypatch):
    monkeypatch.setenv("NO_PROXY", "*")


@pytest.fixture
def server():
    """Repeats the request back, or sends a body of the size in the path."""

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            if self.path.startswith("/size/"):
                body = b"x" * int(self.path.split("/")[2])
            else:
                body = json.dumps({"path": self.path, "headers": dict(self.headers)}).encode()
            self.send_response(500 if self.path.startswith("/broken") else 200)
            self.send_header("X-Repeated", self.headers.get("X-Token", "none"))
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"127.0.0.1:{server.server_port}"
    server.shutdown()


@pytest.fixture
def run(tmp_path):
    def run(rule, value=SECRET, contexts=(), include_context=False, **context):
        (tmp_path / "token").write_text(value)
        secret = {"name": "s", "type": "directory", "path": str(tmp_path), **context}
        rule = {"name": "rule", "type": "http", **rule}
        config = {"contexts": [secret, *contexts], "assertions": [{"name": rule["name"], "rules": [rule]}]}
        output = run_from_config(config, None, include_context=include_context)
        return output["assertions"][0]["results"][0], json.dumps(output)

    return run


@pytest.mark.parametrize(
    "rule",
    [
        {"url": "/ok", "headers": {"X-Token": "{{ s.token }}"}},
        {"url": "/ok?token={{ s.token }}"},
        {"url": "/broken?token={{ s.token }}"},
        {"url": "/ok", "validation": "data.body != 'x{{ b64encode(s.token) }}'"},
        {"url": "/ok", "name": "with {{ s.token }}"},
    ],
    ids=["echoed header", "query", "query in the error", "derived value in the pattern", "name"],
)
def test_secret_values_are_redacted(server, run, rule):
    result, output = run({**rule, "url": f"http://{server}{rule['url']}"}, value="hunter2-secret")
    assert "hunter2-secret" not in output
    assert "aHVudGVyMi1zZWNyZXQ" not in output
    assert "REDACTED" in output
    # What was checked stays, since the operator compares it with the rule's control
    assert result["spec"]["url"].startswith(f"http://{server}/")
    assert result["data"]["outcome"] == "reached"


def test_encoded_secret_values_are_redacted(server, run):
    _, output = run({"url": f"http://{server}/ok?a={quote(SECRET, safe='')}", "headers": {"X-Token": "{{ s.token }}"}})
    for form in (SECRET, json.dumps(SECRET)[1:-1], quote(SECRET), quote(SECRET, safe="")):
        assert json.dumps(form)[1:-1] not in output


def test_secret_in_an_inline_context_is_redacted(server, run):
    contexts = [{"name": "derived", "type": "inline", "data": {"auth": "Token {{ s.token }}"}}]
    _, output = run(
        {"url": f"http://{server}/ok", "headers": {"X-Token": "{{ derived.auth }}"}}, value="hunter2", contexts=contexts
    )
    assert "hunter2" not in output


def test_validation_still_sees_the_secret(server, run):
    rule = {
        "url": f"http://{server}/ok",
        "headers": {"X-Token": "{{ s.token }}"},
        "validation": "parse_json(data.body).headers['X-Token'] == s.token",
    }
    result, output = run(rule, value="hunter2")
    assert result["status"] == "pass"
    assert "hunter2" not in output


def test_other_contexts_and_disabled_redaction_are_unchanged(server, run):
    rule = {"url": f"http://{server}/ok?q={{{{ s.token }}}}"}
    assert "from-configmap" in run(dict(rule), value="from-configmap", sensitive=False)[1]
    assert "from-secret" in run(dict(rule), value="from-secret", include_context=True)[1]


def test_credentials_written_in_a_rule_are_redacted(server, run):
    result, output = run(
        {"url": f"http://user:pass%2Fword@{server}/broken", "headers": {"Authorization": "Bearer abcdef"}}
    )
    assert result["spec"]["url"] == f"http://REDACTED@{server}/broken"
    for secret in ("pass%2Fword", "pass/word", "abcdef"):
        assert secret not in output


@pytest.mark.parametrize(
    "dsn",
    [
        "postgresql://user:pa/hunter2@127.0.0.1:1/db",
        "postgresql://user:pa@hunter2@127.0.0.1:1/db",
        "postgresql://user:%zzhunter2@127.0.0.1:1/db",
        "host=127.0.0.1 port=1 password=pa hunter2",
    ],
)
def test_malformed_dsn_does_not_leak_its_password(run, dsn):
    _, output = run({"type": "postgres", "dsn": "{{ s.token }}", "query": "select 1", "timeout": 2}, value=dsn)
    assert "hunter2" not in output


@pytest.mark.parametrize(
    "url,expected",
    [
        ("https://example.com/a?b=c", "https://example.com/a?b=c"),
        ("https://example.com/@scope/name", "https://example.com/@scope/name"),
        ("https://u:p@example.com:8443/a", "https://REDACTED@example.com:8443/a"),
        ("https://u:pa/ss@example.com/a", "https://REDACTED@example.com/a"),
        ("http://[::1]:80/x", "http://[::1]:80/x"),
    ],
)
def test_redact_url(url, expected):
    assert Redactor(credentials_of_rule({"url": url})).redact_url(url) == expected


def test_url_that_is_a_secret_keeps_its_host():
    url = "https://hooks.example.com/services/T0/B0/xyz"
    assert Redactor({url}).redact_url(url) == "https://hooks.example.com/REDACTED"


def test_short_values_are_not_redacted():
    assert Redactor({"", "a", "1"}).redact("a1") == "a1"


def test_large_body_is_omitted(server, run):
    result, _ = run({"url": f"http://{server}/size/{MAX_BODY_BYTES}"})
    assert len(result["data"]["body"]) == MAX_BODY_BYTES

    large = f"http://{server}/size/{MAX_BODY_BYTES + 1}"
    result, _ = run({"url": large})
    assert result["status"] == "pass"
    assert "body" not in result["data"]
    # The rest of the body could decide this either way
    for expected in ("pass", "fail"):
        result, _ = run({"url": large, "validation": "data.body.contains('y')", "expected": expected})
        assert result["status"] == "error"
    result, _ = run({"url": large, "validation": "data.headers['X-Missing'] == 'y'"})
    assert result["status"] == "fail"

    result, _ = run({"url": large, "expected": "fail"})
    assert result["status"] == "fail"
