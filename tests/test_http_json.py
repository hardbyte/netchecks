"""Tests for JSON request bodies, run against a local echo server."""

import json
import socket
import subprocess
import sys
import threading
from http.server import BaseHTTPRequestHandler, HTTPServer
from urllib.parse import quote

import pytest
from typer.testing import CliRunner

from netcheck.cli import app

runner = CliRunner()
SECRET = "s3cret-value"


@pytest.fixture()
def echo_server():
    received = []

    class EchoHandler(BaseHTTPRequestHandler):
        def do_POST(self):
            body = self.rfile.read(int(self.headers.get("Content-Length") or 0))
            received.append({"method": self.command, "content-type": self.headers.get("Content-Type"), "body": body})
            if self.path == "/redirect":
                self.send_response(302, body.decode())
                self.send_header("Location", f"/missing?{quote(body)}")
                self.end_headers()
                return
            if self.path.startswith("/missing"):
                self.send_response(404)
                self.end_headers()
                return
            self.send_response(200)
            self.send_header("X-Echo", body.decode("latin-1"))
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        do_GET = do_PUT = do_PATCH = do_POST

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), EchoHandler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{server.server_port}/", received
    server.shutdown()
    server.server_close()


@pytest.fixture()
def run_rules(tmp_path):
    def run(*rules, args=()):
        config = {
            "contexts": [{"name": "ctx", "type": "inline", "data": {"token": SECRET, "count": 7}}],
            "assertions": [{"name": "json", "rules": [{"type": "http", **rule} for rule in rules]}],
        }
        path = tmp_path / "config.json"
        path.write_text(json.dumps(config))
        return runner.invoke(app, ["run", "--config", str(path), *args])

    return run


def results(result):
    assert result.exit_code == 0, result.output
    return json.loads(result.stdout)["assertions"][0]["results"]


@pytest.mark.parametrize("method", ["post", "PUT", "patch"])
@pytest.mark.parametrize("body", [{}, [], None, "", 0, False, {"a": [1, 2.5, True, None, {"b": "é"}]}])
def test_json_body_is_sent(echo_server, run_rules, method, body):
    url, received = echo_server

    assert results(run_rules({"url": url, "method": method, "json": body}))[0]["status"] == "pass"

    assert len(received) == 1
    assert received[0]["method"] == method.upper()
    assert received[0]["content-type"] == "application/json"
    assert json.loads(received[0]["body"]) == body


def test_templates_are_typed_and_payload_is_redacted(echo_server, run_rules):
    url, received = echo_server
    rule = {
        "url": url,
        "method": "post",
        "json": {"token": "{{ ctx.token }}", "count": "{{ ctx.count }}"},
        "validation": "parse_json(data.body).token == ctx.token && spec.json.count == 7",
    }

    output = run_rules(rule, args=["--verbose"])

    assert json.loads(received[0]["body"]) == {"token": SECRET, "count": 7}
    result = results(output)[0]
    assert result["status"] == "pass"
    assert result["spec"]["json"] == "REDACTED"
    assert result["data"]["body"] == "REDACTED"
    assert SECRET not in output.output

    result = results(run_rules(rule, args=["--disable-redaction"]))[0]
    assert result["spec"]["json"] == {"token": SECRET, "count": 7}
    assert json.loads(result["data"]["body"])["token"] == SECRET


def test_request_without_body_is_unchanged(echo_server, run_rules):
    url, received = echo_server

    result = results(run_rules({"url": url, "method": "post"}))[0]

    assert received == [{"method": "POST", "content-type": None, "body": b""}]
    assert "json" not in result["spec"]
    assert result["data"]["body"] == ""


def test_json_content_type_can_be_overridden(echo_server, run_rules):
    url, received = echo_server
    headers = {"content-type": "application/merge-patch+json"}

    results(run_rules({"url": url, "method": "patch", "headers": headers, "json": {}}))

    assert received[0]["content-type"] == "application/merge-patch+json"


@pytest.mark.parametrize(
    ("rule", "message"),
    [
        ({"json": {}}, "post, put or patch"),
        ({"method": "delete", "json": {}}, "post, put or patch"),
        ({"method": "post", "json": {}, "headers": {"Content-Type": "text/plain"}}, "Content-Type"),
        ({"method": "post", "body": "x"}, "Use 'json'"),
        ({"method": "post", "json": {}, "body": "x"}, "Use 'json'"),
        ({"method": "post", "json": "{{ ctx.missing }}"}, "ctx.missing"),
        ({"method": "post", "json": "{{ timestamp('2026-01-01T00:00:00Z') }}"}, "can't represent"),
        ({"method": "post", "json": "\ud800"}, "can't represent"),
    ],
)
def test_invalid_rule_stops_the_run_before_any_request(echo_server, run_rules, rule, message):
    url, received = echo_server

    result = run_rules({"url": url, "method": "post", "json": {}}, {"url": url, **rule})

    assert result.exit_code == 1
    assert message in " ".join(result.stderr.split())
    assert received == []


def test_http_command_json_option(echo_server):
    url, received = echo_server
    args = ["http", "--url", url, "--method", "post", "--json", json.dumps({"token": SECRET}), "-v"]

    result = runner.invoke(app, args)

    assert result.exit_code == 0, result.output
    assert json.loads(received[0]["body"]) == {"token": SECRET}
    assert SECRET not in result.output

    assert SECRET in runner.invoke(app, [*args, "--disable-redaction"]).stdout


@pytest.mark.parametrize(
    ("args", "exit_code"), [(["--method", "post", "--json", "{oops"], 2), (["--json", "{}"], 1)]
)
def test_http_command_rejects_invalid_json_option(echo_server, args, exit_code):
    url, received = echo_server

    assert runner.invoke(app, ["http", "--url", url, *args]).exit_code == exit_code
    assert received == []


@pytest.mark.parametrize("expected", ["pass", "fail"])
def test_payload_reflected_in_an_error_is_redacted(echo_server, run_rules, expected):
    url, _ = echo_server
    rule = {"url": f"{url}redirect", "method": "post", "json": "{{ ctx.token }}", "expected": expected}

    output = run_rules(rule)

    result = results(output)[0]
    assert result["status"] == "fail"
    assert result["data"]["status-code"] == 404
    assert result["data"]["exception"] == "HTTPError (details REDACTED)"
    assert SECRET not in output.output
    assert SECRET in run_rules(rule, args=["--disable-redaction"]).stdout


def test_error_without_a_response_keeps_its_details(run_rules):
    # Close the socket before connecting: macOS drops connections to a bound port that isn't listening
    with socket.socket() as unused:
        unused.bind(("127.0.0.1", 0))
        port = unused.getsockname()[1]

    result = results(run_rules({"url": f"http://127.0.0.1:{port}/", "method": "post", "json": {}, "timeout": 5}))[0]

    assert f"port={port}" in result["data"]["exception"]


def test_failed_parse_does_not_log_its_input(tmp_path):
    config = {
        "contexts": [{"name": "ctx", "type": "inline", "data": {"bad": f"{{ {SECRET}: ["}}],
        "assertions": [
            {
                "name": "a",
                "rules": [{"type": "http", "url": "http://127.0.0.1/", "method": "post", "json": "{{ parse_yaml(ctx.bad) }}"}],
            }
        ],
    }
    path = tmp_path / "config.json"
    path.write_text(json.dumps(config))

    # A subprocess, because pytest's log capture hides what the default handler writes to stderr
    result = subprocess.run(
        [sys.executable, "-m", "netcheck.cli", "run", "--config", str(path)], capture_output=True, text=True, check=False
    )

    assert result.returncode == 1
    assert "Could not evaluate template" in " ".join(result.stderr.split())
    assert SECRET not in result.stdout + result.stderr


def test_json_is_ignored_on_other_rule_types(run_rules):
    results(run_rules({"type": "internal", "command": "true", "json": "{{ ctx.missing }}"}))


def test_expected_fail_redacts_payload(echo_server, run_rules):
    url, _ = echo_server
    rule = {"url": url, "method": "post", "json": {"token": "{{ ctx.token }}"}, "expected": "fail"}

    output = run_rules(rule)

    assert results(output)[0]["status"] == "fail"
    assert SECRET not in output.output
