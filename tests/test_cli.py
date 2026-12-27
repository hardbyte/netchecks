import json
import tempfile

import pytest
from typer.testing import CliRunner

import netcheck.runner as netcheck_runner
from netcheck.cli import app

runner = CliRunner()


# To write the stderr and stdout to separate files use:
# uv run netcheck http -v 2> errlog > stdout


def test_invalid_command():
    result = runner.invoke(app, ["unknown"])
    assert result.exit_code != 0


def test_default_dns_check():
    result = runner.invoke(app, ["dns"])
    assert result.exit_code == 0
    assert len(result.stderr) == 0
    data = result.stdout
    json.loads(data)


def test_verbose_default_dns_check():
    result = runner.invoke(app, ["dns", "-v"])
    assert result.exit_code == 0
    assert "DNS" in result.stderr
    assert "Passed" in result.stderr
    assert "github.com" in result.stderr
    data = result.stdout
    json.loads(data)


def test_dns_check_with_custom_validation():
    result = runner.invoke(
        app,
        [
            "dns",
            "--validation-rule",
            "data.canonical_name == 'github.com.' && data.response.contains('NOERROR') && size(data.A)>=1",
        ],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)

    assert data["status"] == "pass"


def test_failing_dns_check_with_custom_validation():
    result = runner.invoke(
        app,
        [
            "dns",
            "--validation-rule",
            "data.canonical_name == 'github.com.' && size(data.A)==0",
        ],
    )
    assert result.exit_code == 0
    print(result.stdout)
    data = json.loads(result.stdout)

    assert data["status"] == "fail"


def test_default_http_check():
    result = runner.invoke(app, ["http"])
    assert result.exit_code == 0
    assert len(result.stderr) == 0
    data = json.loads(result.stdout)
    assert data["status"] == "pass"


def test_verbose_default_http_check():
    result = runner.invoke(app, ["http", "-v"])
    assert result.exit_code == 0
    assert "http" in result.stderr
    assert "Passed" in result.stderr
    assert "github.com/status" in result.stderr
    data = json.loads(result.stdout)
    assert data["status"] == "pass"


def test_default_http_check_should_fail():
    result = runner.invoke(app, ["http", "--should-fail"])
    assert result.exit_code == 0

    data = json.loads(result.stdout)
    assert data["status"] == "fail"


def test_http_check_with_timeout():
    result = runner.invoke(app, ["http", "--timeout", "2.1", "--url", "https://pie.dev/status/200"])
    assert result.exit_code == 0

    data = result.stdout
    payload = json.loads(data)
    assert payload["spec"]["timeout"] == 2.1


def test_http_check_with_headers():
    result = runner.invoke(
        app,
        ["http", "--url", "https://pie.dev/headers", "--header", "X-Test-Header: test"],
    )
    assert result.exit_code == 0, result.stderr

    data = result.stdout
    payload = json.loads(data)
    assert payload["spec"]["headers"]["X-Test-Header"] == "test"
    assert "X-Test-Header" in json.loads(payload["data"]["body"])["headers"]


def test_http_check_with_custom_validation_passing():
    result = runner.invoke(
        app,
        [
            "http",
            "--url",
            "https://pie.dev/headers",
            "--header",
            "X-Test-Header: test",
            "--validation-rule",
            "data.body.contains('X-Test-Header') && data['status-code'] == 200",
        ],
    )
    assert result.exit_code == 0, result.stderr

    data = result.stdout
    payload = json.loads(data)
    assert payload["status"] == "pass"


def test_http_check_with_custom_validation_failing():
    result = runner.invoke(
        app,
        [
            "http",
            "--url",
            "https://pie.dev/headers",
            "--header",
            "X-Test-Header: test",
            "--validation-rule",
            "data.body.contains('missing') && data['status-code'] == 200",
        ],
    )
    assert result.exit_code == 0, result.stderr

    data = result.stdout
    payload = json.loads(data)
    assert payload["status"] == "fail"


@pytest.mark.filterwarnings("ignore:Unverified HTTPS request is being made to host")
def test_run_simple_config(simple_config_filename):
    result = runner.invoke(app, ["run", "--config", simple_config_filename])
    assert result.exit_code == 0
    data = result.stdout
    json.loads(data)


def test_run_invalid_config_unknown_check(invalid_config_filename):
    result = runner.invoke(app, ["run", "--config", invalid_config_filename])
    assert result.exit_code != 0


def test_run_valid_config_expected_fail_check(valid_config_expected_fail_filename):
    result = runner.invoke(app, ["run", "--config", valid_config_expected_fail_filename])
    assert result.exit_code == 0
    data = result.stdout
    json.loads(data)


def test_run_valid_config_unexpected_failures(valid_config_unexpected_fail_filename):
    result = runner.invoke(app, ["run", "--config", valid_config_unexpected_fail_filename])
    assert result.exit_code == 0
    data = result.stdout
    json.loads(data)


def test_run_valid_dns_config(dns_config_filename):
    result = runner.invoke(app, ["run", "--config", dns_config_filename])
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    for assertion in data["assertions"]:
        for result in assertion["results"]:
            assert "status" in result
            assert result["status"] == "pass"


def test_run_valid_dns_custom_config(dns_config_with_validation_filename):
    result = runner.invoke(app, ["run", "--config", dns_config_with_validation_filename])
    assert result.exit_code == 0
    data = json.loads(result.stdout)

    for assertion in data["assertions"]:
        for result in assertion["results"]:
            assert "status" in result
            assert result["status"] == "pass"


def test_run_test_with_context(config_with_context_filename):
    result = runner.invoke(app, ["run", "--config", config_with_context_filename, "--verbose"])
    assert result.exit_code == 0
    data = json.loads(result.stdout)

    for assertion in data["assertions"]:
        for result in assertion["results"]:
            assert "status" in result
            assert result["status"] == "pass"


def test_run_test_with_external_file_context(data_filename):
    # create a temp named file with this json config data:
    test_config = {
        "contexts": [{"name": "balrog", "type": "file", "path": data_filename}],
        "assertions": [
            {
                "name": "header-with-context-works",
                "rules": [
                    {
                        "type": "http",
                        "url": "https://pie.dev/headers",
                        "headers": {"X-Header": "{{ balrog.token }}"},
                        "validation": "parse_json(data.body).headers['X-Header'] == balrog.token",
                    }
                ],
            }
        ],
    }
    with tempfile.NamedTemporaryFile("w", delete=False) as f:
        f.write(json.dumps(test_config))
        test_config_filename = f.name

    result = runner.invoke(app, ["run", "--config", test_config_filename, "--verbose"])
    assert result.exit_code == 0
    data = json.loads(result.stdout)

    for assertion in data["assertions"]:
        for result in assertion["results"]:
            assert "status" in result
            assert result["status"] == "pass"


def test_run_test_with_external_dir_context(data_dir_path):
    # create a temp named file with this json config data:
    test_config = {
        "contexts": [{"name": "context", "type": "directory", "path": data_dir_path}],
        "assertions": [
            {
                "name": "header-with-context-works",
                "rules": [
                    {
                        "type": "http",
                        "url": "https://pie.dev/headers",
                        "headers": {"X-Header": "{{ context.API_TOKEN }}"},
                        "validation": "parse_json(data.body).headers['X-Header'] == context.API_TOKEN",
                    }
                ],
            }
        ],
    }

    with tempfile.NamedTemporaryFile("w", delete=False) as f:
        f.write(json.dumps(test_config))
        test_config_filename = f.name

    result = runner.invoke(app, ["run", "--config", test_config_filename])
    assert result.exit_code == 0, result.stdout
    data = json.loads(result.stdout)

    for assertion in data["assertions"]:
        for result in assertion["results"]:
            assert "status" in result
            assert result["status"] == "pass", result


def test_run_http_config_with_headers(http_headers_config_filename):
    result = runner.invoke(app, ["run", "--config", http_headers_config_filename, "--disable-redaction"])
    assert result.exit_code == 0, result.stderr
    data = result.stdout
    response = json.loads(data)

    test_result = response["assertions"][0]["results"][0]
    assert test_result["spec"]["headers"]["X-Test-Header"] == "value"
    assert "X-Test-Header" in json.loads(test_result["data"]["body"])["headers"]


def test_run_http_config_with_headers_redacted_by_default(http_headers_config_filename):
    result = runner.invoke(app, ["run", "--config", http_headers_config_filename])
    assert result.exit_code == 0, result.stderr
    data = result.stdout
    response = json.loads(data)

    test_result = response["assertions"][0]["results"][0]
    assert test_result["spec"]["headers"] == "REDACTED"
    # Note that the "sensitive" header could be present in the response body:
    assert "X-Test-Header" in json.loads(test_result["data"]["body"])["headers"]


def test_run_internal_config_default(internal_config_filename):
    result = runner.invoke(app, ["run", "--config", internal_config_filename])
    assert result.exit_code == 0, result.stderr
    data = result.stdout
    response = json.loads(data)

    expected_pass_result = response["assertions"][0]["results"][0]
    expected_fail_result = response["assertions"][1]["results"][0]

    assert "status" in expected_pass_result
    assert "status" in expected_fail_result

    assert expected_pass_result["status"] == "pass"
    assert expected_fail_result["status"] == "fail"


def test_default_tcp_check():
    result = runner.invoke(app, ["tcp"])
    assert result.exit_code == 0
    assert len(result.stderr) == 0
    data = json.loads(result.stdout)
    assert data["status"] == "pass"
    assert data["spec"]["type"] == "tcp"
    assert data["data"]["connected"] is True


def test_verbose_tcp_check():
    result = runner.invoke(app, ["tcp", "-v"])
    assert result.exit_code == 0
    assert "TCP" in result.stderr
    assert "Passed" in result.stderr
    data = json.loads(result.stdout)
    assert data["status"] == "pass"


def test_tcp_check_should_fail():
    result = runner.invoke(app, ["tcp", "--should-fail"])
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["status"] == "fail"


def test_tcp_check_connection_refused():
    result = runner.invoke(app, ["tcp", "--host", "localhost", "--port", "1"])
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["data"]["connected"] is False
    assert data["data"]["error"] is not None
    assert data["status"] == "fail"


def test_tcp_check_with_loopback_source_ip():
    """Binding to 127.0.0.1 should still let us reach a localhost port — we just
    confirm the option flows through to the spec and doesn't break the probe."""
    result = runner.invoke(
        app,
        ["tcp", "--host", "localhost", "--port", "1", "--source-ip", "127.0.0.1"],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["spec"]["source-ip"] == "127.0.0.1"


def test_tcp_check_invalid_source_ip_fails_gracefully():
    """A source IP not assigned to any local interface should fail the probe,
    not crash the CLI."""
    result = runner.invoke(
        app,
        ["tcp", "--host", "localhost", "--port", "1", "--source-ip", "10.99.99.99"],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["spec"]["source-ip"] == "10.99.99.99"
    assert data["data"]["connected"] is False
    assert data["data"]["error"] is not None


def test_http_check_invalid_source_ip_fails_gracefully():
    result = runner.invoke(
        app,
        ["http", "--url", "https://example.com", "--source-ip", "10.99.99.99"],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["spec"]["source-ip"] == "10.99.99.99"
    assert "exception-type" in data["data"]


def test_dns_check_invalid_source_ip_fails_gracefully():
    result = runner.invoke(
        app,
        ["dns", "--host", "example.com", "--source-ip", "10.99.99.99"],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["spec"]["source-ip"] == "10.99.99.99"
    assert data["data"]["response-code"] != "NOERROR"


def test_tcp_check_with_custom_validation():
    result = runner.invoke(
        app,
        [
            "tcp",
            "--validation-rule",
            "data.connected == true && data.error == null",
        ],
    )
    assert result.exit_code == 0
    data = json.loads(result.stdout)
    assert data["status"] == "pass"


def test_run_tcp_config(tcp_config_filename):
    result = runner.invoke(app, ["run", "--config", tcp_config_filename])
    assert result.exit_code == 0
    data = json.loads(result.stdout)

    tcp_pass = data["assertions"][0]["results"][0]
    assert tcp_pass["status"] == "pass"
    assert tcp_pass["spec"]["type"] == "tcp"
    assert tcp_pass["data"]["connected"] is True

    tcp_fail = data["assertions"][1]["results"][0]
    assert tcp_fail["status"] == "pass"  # expected: fail + connection refused = pass


def test_postgres_cli_verbose(monkeypatch):
    monkeypatch.setattr(
        netcheck_runner,
        "postgres_query_check",
        lambda **kwargs: {
            "spec": {"type": "postgres", "dsn": kwargs["dsn"], "query": kwargs["query"]},
            "data": {"success": True},
        },
    )

    result = runner.invoke(
        app,
        ["postgres", "--dsn", "postgres://example/db", "--query", "select 1", "-v"],
    )

    assert result.exit_code == 0, result.stderr
    assert "Postgres" in result.stderr
    assert "Passed" in result.stderr
    data = json.loads(result.stdout)
    assert data["status"] == "pass"


def test_postgres_cli_disable_redaction(monkeypatch):
    monkeypatch.setattr(
        netcheck_runner,
        "postgres_query_check",
        lambda **kwargs: {
            "spec": {"type": "postgres", "dsn": kwargs["dsn"], "query": kwargs["query"]},
            "data": {"success": True},
        },
    )

    result = runner.invoke(
        app,
        ["postgres", "--dsn", "postgres://user:secret@example/db", "--query", "select 1", "--disable-redaction"],
    )

    assert result.exit_code == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["spec"]["dsn"] == "postgres://user:secret@example/db"


def test_postgres_cli_redacts_dsn_by_default(monkeypatch):
    monkeypatch.setattr(
        netcheck_runner,
        "postgres_query_check",
        lambda **kwargs: {
            "spec": {"type": "postgres", "dsn": kwargs["dsn"], "query": kwargs["query"]},
            "data": {"success": True},
        },
    )

    result = runner.invoke(app, ["postgres", "--dsn", "postgres://user:secret@example/db", "--query", "select 1"])

    assert result.exit_code == 0, result.stderr
    data = json.loads(result.stdout)
    assert data["status"] == "pass"
    assert data["spec"]["dsn"] == "REDACTED"


def test_run_config_supports_validate_pattern(monkeypatch):
    monkeypatch.setattr(
        netcheck_runner,
        "postgres_query_check",
        lambda **kwargs: {
            "spec": {"type": "postgres", "dsn": kwargs["dsn"], "query": kwargs["query"]},
            "data": {"success": True, "rows": [{"answer": 42}]},
        },
    )
    test_config = {
        "assertions": [
            {
                "name": "postgres-validate-pattern",
                "rules": [
                    {
                        "name": "answer-is-42",
                        "type": "postgres",
                        "dsn": "postgres://example",
                        "query": "select 42 as answer",
                        "validate": {"pattern": "data.rows[0].answer == 42"},
                    }
                ],
            }
        ]
    }

    with tempfile.NamedTemporaryFile("w", delete=False) as f:
        f.write(json.dumps(test_config))
        test_config_filename = f.name

    result = runner.invoke(app, ["run", "--config", test_config_filename])

    assert result.exit_code == 0, result.stderr
    data = json.loads(result.stdout)
    result = data["assertions"][0]["results"][0]
    assert result["name"] == "answer-is-42"
    assert result["status"] == "pass"
    assert result["spec"]["pattern"] == "data.rows[0].answer == 42"


@pytest.mark.parametrize("from_env", [True, False])
def test_start_delay_comes_before_the_first_check(monkeypatch, tmp_path, from_env):
    events = []
    monkeypatch.setattr(netcheck_runner.time, "sleep", lambda seconds: events.append(seconds))
    check = netcheck_runner.check_individual_assertion
    monkeypatch.setattr(
        netcheck_runner,
        "check_individual_assertion",
        lambda *args, **kwargs: events.append("check") or check(*args, **kwargs),
    )
    config = tmp_path / "config.json"
    rule = {"name": "a", "type": "internal", "validation": "true"}
    config.write_text(json.dumps({"assertions": [{"name": "a", "rules": [rule, rule]}]}))

    def run(delay):
        events.clear()
        args = [] if from_env else [f"--start-delay={delay}"]
        env = {"NETCHECK_START_DELAY": delay} if from_env else {}
        return runner.invoke(app, ["run", "--config", str(config), *args], env=env)

    assert run("7").exit_code == 0
    assert events == [7, "check", "check"]
    assert run("0").exit_code == 0
    assert events == ["check", "check"]
    assert run("-1").exit_code == 2
    assert run("soon").exit_code == 2
    assert events == []

    # An invalid configuration is reported right away
    config.write_text(json.dumps({"assertions": [{"name": "a", "rules": [{**rule, "type": "unknown"}]}]}))
    assert run("7").exit_code == 1
    assert events == []


def test_run_does_not_wait_by_default(monkeypatch, tmp_path):
    monkeypatch.delenv("NETCHECK_START_DELAY", raising=False)
    monkeypatch.setattr(netcheck_runner.time, "sleep", lambda seconds: pytest.fail("should not wait"))
    config = tmp_path / "config.json"
    config.write_text(json.dumps({"assertions": []}))
    assert runner.invoke(app, ["run", "--config", str(config)]).exit_code == 0
