"""A rule that has no true or false answer must not pass, whichever result was expected."""

import http.server
import json
import re
import socket
import ssl
import threading
from pathlib import Path

import dns.resolver
import pytest
import requests
import yaml
from typer.testing import CliRunner

from netcheck import runner as netcheck_runner
from netcheck.cli import NetcheckTestType, app
from netcheck.runner import EXPECTED_VALUES, RULE_TYPES, check_individual_assertion, run_from_config, validate_rule
from netcheck.validation import NetcheckConfigError

cli = CliRunner()
REPO = Path(__file__).parent.parent
SECRET = "hunter2"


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
def server():
    class Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.server.requests += 1
            if self.path.startswith("/redirect?"):
                self.send_response(302)
                self.send_header("Location", self.path.split("?")[1])
                self.send_header("Content-Length", "0")
                self.end_headers()
                return
            body = f"false: [{SECRET}".encode() if self.path == "/secret" else b"false"
            self.send_response(200)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *args):
            pass

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.requests = 0
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield server
    server.shutdown()
    server.server_close()


@pytest.fixture
def unresolvable(monkeypatch):
    def fail(*args, **kwargs):
        raise socket.gaierror(socket.EAI_NONAME, "Name or service not known")

    monkeypatch.setattr(socket, "getaddrinfo", fail)


@pytest.fixture
def dns_result(monkeypatch):
    def install(**data):
        monkeypatch.setattr("netcheck.checks.dns.get_A_records_by_dns_lookup", lambda *a, **kw: dict(data))

    return install


@pytest.fixture
def postgres_result(monkeypatch):
    def install(result):
        def execute(**kwargs):
            if isinstance(result, Exception):
                raise result
            return result

        monkeypatch.setattr("netcheck.checks.postgres._execute_query", execute)

    return install


def run_rule(pattern=None, contexts=(), **rule):
    if pattern is not None:
        rule["validate"] = {"pattern": pattern}
    config = {"assertions": [{"name": "test", "rules": [{"timeout": 2, **rule}]}], "contexts": list(contexts)}
    return run_from_config(config, err_console=None)["assertions"][0]["results"][0]


def http_rule(server, path="/"):
    return {"type": "http", "url": f"http://127.0.0.1:{server.server_port}{path}"}


def tcp_rule(port):
    return {"type": "tcp", "host": "127.0.0.1", "port": port}


# --- rules that can't be evaluated ---


@pytest.mark.parametrize(
    ("pattern", "reason"),
    [
        ("data['status_code'] == 200", "missing key 'status_code'"),
        ("data.status_code == 200", "missing key 'status_code'"),
        ("datta.x == 1", "undefined variable or function, or a function call failed"),
        ("containz(data.body, 'x')", "undefined variable or function, or a function call failed"),
        ("data.body > 100", "an operator doesn't support these operand types"),
        ("data['status-code'].contains('2')", "undefined variable or function, or a function call failed"),
        ("parse_json(data.body).x[3] == 1", "an operator doesn't support these operand types"),
        ("1 / 0 == 1", "ZeroDivisionError"),
    ],
)
def test_http_rule_error_with_a_response(server, pattern, reason):
    result = run_rule(pattern, expected="fail", **http_rule(server))
    assert result["status"] == "error"
    assert result["message"] == f"Could not evaluate the validation rule: {reason}"

    result = run_rule(pattern, expected="pass", **http_rule(server))
    assert result["status"] == "fail"
    assert result["message"] == f"Could not evaluate the validation rule: {reason}"


def test_missing_key_without_a_response_still_means_blocked(closed_port):
    rule = {"type": "http", "url": f"http://127.0.0.1:{closed_port}/"}
    result = run_rule("data['status-code'] == 200", expected="fail", **rule)
    assert result["status"] == "pass"
    assert "message" not in result

    result = run_rule("data['status-code'] == 200", expected="pass", **rule)
    assert result["status"] == "fail"
    assert "without a response: missing key 'status-code'" in result["message"]


def test_undefined_variable_does_not_hide_a_block(closed_port):
    rule = {"type": "http", "url": f"http://127.0.0.1:{closed_port}/"}
    assert run_rule("datta.x == 1", expected="fail", **rule)["status"] == "pass"


def test_missing_key_when_reached_without_a_status_code(server, closed_port, monkeypatch):
    pattern = "data['status_code'] == 200"
    # A redirect to a destination that can't be reached
    result = run_rule(pattern, expected="fail", **http_rule(server, f"/redirect?http://127.0.0.1:{closed_port}/"))
    assert result["data"]["outcome"] == "reached"
    assert "status-code" not in result["data"]
    assert result["status"] == "error"

    def fail(*args, **kwargs):
        raise requests.exceptions.SSLError(ssl.SSLCertVerificationError("self-signed certificate"))

    monkeypatch.setattr(requests.Session, "request", fail)
    result = run_rule(pattern, expected="fail", type="http", url="https://127.0.0.1/")
    assert result["data"]["outcome"] == "reached"
    assert result["status"] == "error"


def test_short_circuited_error_is_not_an_error(server):
    result = run_rule("data['status-code'] == 200 || data.missing", expected="pass", **http_rule(server))
    assert result["status"] == "pass"


def test_tcp_rule_error(server, closed_port):
    pattern = "data.is_connected == true"
    result = run_rule(pattern, expected="fail", **tcp_rule(server.server_port))
    assert result["status"] == "error"
    assert "'is_connected'" in result["message"]
    assert run_rule(pattern, expected="fail", **tcp_rule(closed_port))["status"] == "pass"


def test_dns_rule_error(dns_result):
    pattern = "data.AAAA.size() > 0"
    dns_result(**{"response-code": "NOERROR", "A": ["10.0.0.1"]})
    assert run_rule(pattern, expected="fail", type="dns", host="example.com")["status"] == "error"
    dns_result(**{"response-code": "NXDOMAIN"})
    assert run_rule(pattern, expected="fail", type="dns", host="example.com")["status"] == "pass"


def test_dns_default_rule_is_unchanged(monkeypatch):
    class Resolver:
        def resolve(self, *args, **kwargs):
            raise dns.resolver.NXDOMAIN()

    monkeypatch.setattr(dns.resolver, "get_default_resolver", Resolver)
    assert run_rule(type="dns", host="example.com", expected="fail")["status"] == "pass"
    result = run_rule(type="dns", host="example.com", expected="pass")
    assert result["status"] == "fail"
    assert "message" not in result


def test_postgres_rule_error(postgres_result):
    rule = {"type": "postgres", "dsn": "postgresql://", "query": "select 1"}
    pattern = "data.rows[0].answer == 1"
    postgres_result({"rows": [], "columns": ["answer"], "row-count": 0})
    result = run_rule(pattern, expected="fail", **rule)
    assert result["status"] == "error"
    assert "IndexError" in result["message"]
    postgres_result(PermissionError("denied"))
    assert run_rule(pattern, expected="fail", **rule)["status"] == "pass"


def test_internal_rule_error():
    # Nothing can be blocked, so a missing key is always a mistake
    contexts = [{"name": "ctx", "type": "inline", "data": {"key": "value"}}]
    result = run_rule("ctx.kee == 'other'", contexts, type="internal", expected="fail")
    assert result["status"] == "error"
    assert run_rule("ctx.key == 'other'", contexts, type="internal", expected="fail")["status"] == "pass"


@pytest.mark.parametrize("expected", ["pass", "fail"])
@pytest.mark.parametrize(
    "pattern",
    [
        "parse_yaml(data.body).x == 1",
        "parse_json(data.body).x == 1",
        "b64decode(data.body) == 'x'",
        "duration(data.body) > duration('1s')",
        "'x'.matches(data.body)",
        "data[data.body] == 1",
        "spec[data.body + 'x'] == 1",
        "int(data.body) == 1",
    ],
)
def test_messages_do_not_quote_the_data(server, expected, pattern):
    message = run_rule(pattern, expected=expected, **http_rule(server, "/secret"))["message"]
    assert SECRET not in message
    assert "false" not in message


# --- results other than true and false ---


@pytest.mark.parametrize("expected", ["pass", "fail", None])
@pytest.mark.parametrize(
    ("pattern", "type_name"), [("data.body", "str"), ("size(data.body)", "int"), ("null", "NoneType"), ("[]", "list")]
)
def test_non_boolean_http_result_is_an_error(server, expected, pattern, type_name):
    result = run_rule(pattern, expected=expected, **http_rule(server))
    assert result["status"] == "error"
    assert result["message"] == (
        f"Invalid validation rule: it must be true or false, but its result has type {type_name}"
    )


@pytest.mark.parametrize("expected", ["pass", "fail"])
def test_non_boolean_result_is_an_error_for_every_type(expected, server, closed_port, dns_result, postgres_result):
    dns_result(**{"response-code": "NOERROR", "A": []})
    postgres_result({"rows": [], "columns": [], "row-count": 0})
    rules = [
        http_rule(server),
        tcp_rule(server.server_port),
        tcp_rule(closed_port),
        {"type": "dns", "host": "example.com"},
        {"type": "postgres", "dsn": "postgresql://", "query": "select 1"},
        {"type": "postgres-grants", "dsn": f"postgresql://127.0.0.1:{closed_port}/db"},
        {"type": "internal"},
    ]
    assert {rule["type"] for rule in rules} == set(RULE_TYPES)
    for rule in rules:
        assert run_rule("data.startTimestamp", expected=expected, **rule)["status"] == "error", rule


# --- invalid configuration ---


@pytest.mark.parametrize(
    ("invalid", "message"),
    [
        ({"expected": "Fail"}, "'expected' must be 'pass' or 'fail'"),
        ({"expected": "failed"}, "'expected' must be 'pass' or 'fail'"),
        ({"expected": ""}, "'expected' must be 'pass' or 'fail'"),
        ({"expected": False}, "'expected' must be 'pass' or 'fail'"),
        ({"expected": ["fail"]}, "'expected' must be 'pass' or 'fail'"),
        ({"type": "blarg"}, "'type' must be one of dns, http"),
        ({"type": "HTTP"}, "'type' must be one of dns, http"),
        ({"type": None}, "'type' must be one of dns, http"),
        ({"validation": True}, "pattern must be a string"),
        ({"validate": {"pattern": False}}, "pattern must be a string"),
        ({"validate": {"pattern": "data ="}}, "not a valid CEL expression"),
        ({"validate": {"pattern": ""}}, "not a valid CEL expression"),
        ({"validation": ""}, "not a valid CEL expression"),
        ({"validate": None}, "'validate' must be an object"),
        ({"validate": "data.connected"}, "'validate' must be an object"),
        ({"url": None}, "'url' must be a non-empty string"),
        ({"type": "tcp", "port": 1}, "'host' must be a non-empty string"),
        ({"type": "tcp", "host": 1, "port": 1}, "'host' must be a non-empty string"),
        ({"type": "tcp", "host": "h"}, "'port' must be a number"),
        ({"type": "tcp", "host": "h", "port": "https"}, "'port' must be a number"),
        ({"type": "tcp", "host": "h", "port": 0}, "'port' must be a number"),
        ({"type": "tcp", "host": "h", "port": 65536}, "'port' must be a number"),
        ({"type": "dns"}, "'host' must be a non-empty string"),
        ({"type": "postgres", "dsn": "d"}, "'query' must be a non-empty string"),
        ({"type": "postgres-grants"}, "'dsn' must be a string"),
    ],
)
def test_invalid_rule_stops_the_run_before_any_check(server, tmp_path, invalid, message):
    bad = {"name": "bad-rule", **http_rule(server), **invalid}
    config = {
        "assertions": [
            {"name": "good", "rules": [http_rule(server)]},
            {"name": "bad", "rules": [bad]},
        ]
    }
    with pytest.raises(NetcheckConfigError, match=f"Assertion 'bad', rule 'bad-rule': .*{re.escape(message)}"):
        run_from_config(config, err_console=None)

    path = tmp_path / "config.json"
    path.write_text(json.dumps(config))
    result = cli.invoke(app, ["run", "--config", str(path)])
    assert result.exit_code == 1
    assert result.stdout == ""
    assert "Invalid configuration" in result.stderr
    assert server.requests == 0


def test_missing_type_is_a_configuration_error():
    with pytest.raises(NetcheckConfigError, match="'type' must be one of"):
        run_rule(host="example.com")


def test_expected_and_type_are_checked_after_templating(closed_port):
    contexts = [{"name": "ctx", "type": "inline", "data": {"type": "tcp", "expected": "fail", "secret": SECRET}}]
    rule = {**tcp_rule(closed_port), "type": "{{ ctx.type }}"}
    assert run_rule(None, contexts, expected="{{ ctx.expected }}", **rule)["status"] == "pass"
    for invalid in ({"expected": "{{ ctx.secret }}"}, {"type": "{{ ctx.secret }}"}):
        with pytest.raises(NetcheckConfigError) as e:
            run_rule(None, contexts, **{**rule, **invalid})
        assert SECRET not in str(e.value)


def test_syntax_error_does_not_quote_a_templated_pattern():
    contexts = [{"name": "ctx", "type": "inline", "data": {"secret": f"{SECRET}'"}}]
    with pytest.raises(NetcheckConfigError) as e:
        run_rule("data.x == '{{ ctx.secret }}'", contexts, type="internal")
    assert SECRET not in str(e.value)


def test_empty_dsn_leaves_the_connection_settings_to_libpq():
    validate_rule({"type": "postgres", "dsn": "", "query": "select 1"})
    validate_rule({"type": "postgres-grants", "dsn": ""})


@pytest.mark.parametrize("command", [["http"], ["dns"], ["tcp"], ["postgres", "--dsn", "d", "--query", "q"]])
@pytest.mark.parametrize("pattern", ["data =", ""])
def test_validation_rule_option_is_checked(command, pattern):
    result = cli.invoke(app, [*command, "--validation-rule", pattern])
    assert result.exit_code == 1
    assert result.stdout == ""
    assert "not a valid CEL expression" in result.stderr


def test_json_keeps_its_types_when_the_rule_type_is_a_template(monkeypatch):
    sent = {}

    def check(*args, json_body, **kwargs):
        sent["json"] = json_body
        return {"spec": {}, "data": {"outcome": "reached", "status-code": 200}}

    monkeypatch.setattr("netcheck.runner.http_request_check", check)
    contexts = [{"name": "ctx", "type": "inline", "data": {"type": "http", "count": 3}}]
    body = {"count": "{{ ctx.count }}"}
    run_rule(None, contexts, type="{{ ctx.type }}", url="http://h/", method="post", json=body)
    assert sent["json"] == {"count": 3}


def test_library_callers_get_the_same_check_of_expected(closed_port):
    with pytest.raises(NetcheckConfigError):
        check_individual_assertion("tcp", {**tcp_rule(closed_port), "expected": "Fail"}, err_console=None)


# --- true, but without testing the destination ---


@pytest.mark.parametrize(
    "pattern",
    [
        "data.connected == false",
        "!data.connected",
        "data.connected == false && data.error != null",
        "data.error.contains('Name or service')",
        "data.connected == false // data.outcome",
        "data.connected == false && 'data.outcome' != ''",
        "has(data.outcome) && data.connected == false",
        "data.connected == false || data.outcome == 'blocked'",
    ],
)
def test_inconclusive_tcp_does_not_prove_a_block(unresolvable, pattern):
    result = run_rule(pattern, type="tcp", host="typo.example", port=443, expected="pass")
    assert result["data"]["outcome"] == "inconclusive"
    assert result["status"] == "error"
    assert "data.outcome" in result["message"]


@pytest.mark.parametrize("pattern", ["!('status-code' in data)", "data['exception-type'] == 'ConnectionError'"])
def test_inconclusive_http_does_not_prove_a_block(unresolvable, pattern):
    assert run_rule(pattern, type="http", url="http://typo.example/", expected="pass")["status"] == "error"


@pytest.mark.parametrize(
    "pattern",
    [
        "data.outcome == 'inconclusive'",
        "data['outcome'] != 'reached'",
        "data[r'outcome'] == 'inconclusive'",
        "[data].exists(d, d.outcome == 'inconclusive')",
        'data["outcome"] in ["blocked", "inconclusive"] && data.connected == false',
    ],
)
def test_rule_that_reads_the_outcome_decides_for_itself(unresolvable, pattern):
    assert run_rule(pattern, type="tcp", host="typo.example", port=443, expected="pass")["status"] == "pass"


def test_messages_and_exceptions_do_not_quote_a_header():
    # A Secret that ends with a newline makes an invalid header, and the error quotes its value
    rule = {"type": "http", "url": "http://127.0.0.1/", "headers": {"Authorization": f"Bearer {SECRET}\n"}}
    for expected, pattern in [("fail", None), ("pass", "!('status-code' in data)"), ("pass", None)]:
        result = run_rule(pattern, expected=expected, **rule)
        assert result["data"]["exception-type"] == "InvalidHeader"
        assert SECRET not in json.dumps(result)


def test_inconclusive_check_can_still_fail(unresolvable):
    rule = {"type": "tcp", "host": "typo.example", "port": 443, "expected": "pass"}
    assert run_rule("data.connected == true", **rule)["status"] == "fail"
    assert run_rule("data.outcome == 'blocked'", **rule)["status"] == "fail"


def test_blocked_connection_satisfies_a_rule_that_asserts_it(closed_port):
    assert run_rule("data.connected == false", expected="pass", **tcp_rule(closed_port))["status"] == "pass"


# --- command line ---


@pytest.fixture
def write_config(tmp_path):
    def write(*patterns):
        rules = [{"type": "internal", "validation": pattern} for pattern in patterns]
        path = tmp_path / "config.json"
        path.write_text(json.dumps({"assertions": [{"name": "a", "rules": rules}]}))
        return str(path)

    return write


@pytest.mark.parametrize(
    ("patterns", "exit_code"),
    [(["true"], 0), (["true", "false"], 3), (["true", "'text'"], 3), ([], 3)],
)
def test_exit_code_option(write_config, patterns, exit_code):
    config = write_config(*patterns)
    without = cli.invoke(app, ["run", "--config", config])
    assert without.exit_code == 0

    result = cli.invoke(app, ["run", "--config", config, "--exit-code"])
    assert result.exit_code == exit_code
    # The results are printed either way
    assert len(json.loads(result.stdout)["assertions"][0]["results"]) == len(patterns)


def test_verbose_output_explains_an_error(server):
    args = ["tcp", "--host", "127.0.0.1", "--port", str(server.server_port), "-v", "--validation-rule", "data.outcome"]
    result = cli.invoke(app, args)
    assert result.exit_code == 0
    assert "Invalid validation rule" in result.stderr


# --- the NetworkAssertion CRD ---


@pytest.mark.parametrize(
    "path",
    ["operator/charts/netchecks/templates/crds/networkassertions.yaml", "operator/manifests/deploy.yaml"],
)
def test_crd_accepts_the_same_values(path):
    text = re.sub(r"^\s*\{\{.*\}\}\n", "", (REPO / path).read_text(), flags=re.MULTILINE)
    text = text.replace("annotations:\n  labels:", "labels:")
    crd = next(
        doc
        for doc in yaml.safe_load_all(text)
        if doc and doc["kind"] == "CustomResourceDefinition" and doc["spec"]["names"]["kind"] == "NetworkAssertion"
    )
    spec = crd["spec"]["versions"][0]["schema"]["openAPIV3Schema"]["properties"]["spec"]
    rule = spec["properties"]["rules"]["items"]["properties"]

    assert rule["expected"]["nullable"] is True

    def enum(field):
        return next(option["enum"] for option in rule[field]["anyOf"] if "enum" in option)

    assert sorted(enum("type")) == sorted(RULE_TYPES) == sorted(t.value for t in NetcheckTestType)
    assert sorted(enum("expected")) == sorted(EXPECTED_VALUES) == ["fail", "pass"]


def test_every_rule_type_has_a_check():
    source = Path(netcheck_runner.__file__).read_text()
    for rule_type in RULE_TYPES:
        assert f'case "{rule_type}"' in source
