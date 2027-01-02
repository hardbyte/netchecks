import asyncio
import json
import logging
import shutil
from enum import Enum
from pathlib import Path

import typer
import yaml
from rich import print_json
from rich.console import Console
from rich.markup import escape

from netcheck.canary import Canary, CanaryConfigError, parse_tokens
from netcheck.checks.dns import DEFAULT_DNS_VALIDATION_RULE
from netcheck.checks.http import NetcheckHttpMethod
from netcheck.checks.postgres import DEFAULT_POSTGRES_VALIDATION_RULE
from netcheck.checks.tcp import DEFAULT_TCP_VALIDATION_RULE
from netcheck.matrix import MatrixError, matrix_baseline, matrix_grid, new_matrix
from netcheck.runner import check_individual_assertion, run_from_config
from netcheck.validation import NetcheckConfigError
from netcheck.version import NETCHECK_VERSION

app = typer.Typer(no_args_is_help=True)
matrix_app = typer.Typer(no_args_is_help=True, help="Create a NetworkMatrix and work with its results")
app.add_typer(matrix_app, name="matrix")
logger = logging.getLogger("netcheck")
# logging.basicConfig(level=logging.INFO)
logging.captureWarnings(True)

err_console = Console(stderr=True)

# Differs from the exit codes for an invalid configuration (1) and invalid arguments (2)
EXIT_CODE_ASSERTION_FAILED = 3


class NetcheckOutputType(str, Enum):
    json = "json"


class NetcheckTestType(str, Enum):
    dns = "dns"
    http = "http"
    tcp = "tcp"
    internal = "internal"
    postgres = "postgres"
    postgres_grants = "postgres-grants"


def show_version(value: bool = True):
    """Print netcheck version"""
    if value:
        typer.echo(f"Netcheck version {NETCHECK_VERSION}")
        raise typer.Exit()


def exit_for_config_error(error: NetcheckConfigError):
    err_console.print(f"Invalid configuration: {error}", markup=False)
    raise typer.Exit(code=1)


def run_check(*args, **kwargs):
    try:
        return check_individual_assertion(*args, **kwargs)
    except NetcheckConfigError as e:
        exit_for_config_error(e)


@app.callback()
def common(
    ctx: typer.Context,
    version: bool = typer.Option(None, "--version", callback=show_version, is_eager=True),
):
    pass


@app.command()
def run(
    config: Path = typer.Option(
        ...,
        "--config",
        "-c",
        exists=True,
        file_okay=True,
        help="Config file with netcheck assertions",
    ),
    # output: Optional[NetcheckOutputType] = typer.Option(
    #     NetcheckOutputType.json, "-o", "--output", help="Output format"
    # ),
    verbose: bool = typer.Option(False, "-v", "--verbose"),
    disable_redaction: bool = typer.Option(False, "--disable-redaction", is_flag=True),
    start_delay: int = typer.Option(
        0,
        "--start-delay",
        envvar="NETCHECK_START_DELAY",
        min=0,
        metavar="SECONDS",
        help="Wait before the first check, so that network policies can take effect on a new pod",
    ),
    recheck_delay: int = typer.Option(
        0,
        "--recheck-delay",
        envvar="NETCHECK_RECHECK_DELAY",
        min=0,
        metavar="SECONDS",
        help="Check blocked destinations again this long after the last check, in case access was still being set up",
    ),
    exit_code: bool = typer.Option(
        False,
        "--exit-code",
        is_flag=True,
        help=f"Exit with code {EXIT_CODE_ASSERTION_FAILED} unless every rule passes and at least one ran",
    ),
):
    """
    Carry out all network assertions in given config file.

    """
    with config.open() as f:
        data = json.load(f)

    # TODO: Validate the config format once stable
    try:
        overall_results = run_from_config(data, err_console, verbose, disable_redaction, start_delay, recheck_delay)
    except NetcheckConfigError as e:
        exit_for_config_error(e)

    if not verbose:
        # Unless we are in verbose mode we strip the context from
        # the output
        overall_results.pop("context", None)

    print_json(data=overall_results)

    statuses = {result["status"] for assertion in overall_results["assertions"] for result in assertion["results"]}
    if exit_code and statuses != {"pass"}:
        raise typer.Exit(code=EXIT_CODE_ASSERTION_FAILED)


def read_objects(file: typer.FileText) -> dict:
    try:
        return json.load(file)
    except json.JSONDecodeError as e:
        raise MatrixError(f"The input isn't JSON: {e}") from None


def exit_for_matrix_error(error: MatrixError):
    err_console.print(str(error), markup=False, soft_wrap=True)
    raise typer.Exit(code=1)


def print_manifest(manifest: dict, notes: list[str], comments: list[str]):
    for note in notes:
        err_console.print(note, markup=False, soft_wrap=True)
    for comment in comments:
        typer.echo(f"# {comment}")
    typer.echo(yaml.safe_dump(manifest, sort_keys=False, allow_unicode=True), nl=False)


@matrix_app.command(name="new")
def print_new_matrix(
    name: str = typer.Argument(help="Name of the NetworkMatrix"),
    file: typer.FileText = typer.Argument(
        "-", help="JSON list with workloads and Services. Read from stdin by default"
    ),
    namespaces: list[str] = typer.Option(
        [], "-n", "--namespace", help="Namespace to use from the input. Can be repeated. All of them by default"
    ),
):
    """
    Create a NetworkMatrix that checks every Service from every workload

    Prints the manifest, for example from:
    kubectl get deployments,statefulsets,daemonsets,services -A -o json | netcheck matrix new shop -n orders -n web
    """
    try:
        manifest, notes = new_matrix(read_objects(file), name, namespaces)
    except MatrixError as e:
        exit_for_matrix_error(e)
    comments = [
        "Remove what you don't want to check, and add destinations outside of these namespaces.",
        "Set spec.schedule to repeat the checks.",
    ]
    print_manifest(manifest, notes, comments)


@matrix_app.command(name="show")
def print_matrix_grid(
    file: typer.FileText = typer.Argument(
        "-", help="ClusterPolicyReport of a NetworkMatrix as JSON. Read from stdin by default"
    ),
):
    """
    Show which workloads reached which destinations as a grid

    Reads the report of a NetworkMatrix, for example from:
    kubectl get clusterpolicyreport/shop -o json | netcheck matrix show
    """
    colors = {"pass": "green", "fail": "red", "error": "red", "warn": "yellow"}
    try:
        lines = matrix_grid(read_objects(file), width=shutil.get_terminal_size().columns)
    except MatrixError as e:
        exit_for_matrix_error(e)
    for line in lines:
        typer.echo("".join(typer.style(text, fg=colors.get(result)) for text, result in line).rstrip())


@matrix_app.command(name="baseline")
def print_matrix_baseline(
    file: typer.FileText = typer.Argument(
        "-", help="JSON list with a NetworkMatrix and its ClusterPolicyReport. Read from stdin by default"
    ),
):
    """
    Add the access that a NetworkMatrix found to its allowFrom lists

    Prints the changed manifest, for example from:
    kubectl get networkmatrix/shop clusterpolicyreport/shop -o json | netcheck matrix baseline
    """
    try:
        manifest, notes = matrix_baseline(read_objects(file))
    except MatrixError as e:
        exit_for_matrix_error(e)
    comments = [
        "Review each source in allowFrom before you apply this. It includes all access",
        "that was possible, also if it shouldn't be.",
    ]
    print_manifest(manifest, notes, comments)


@app.command()
def canary(
    tokens: str = typer.Option(
        ...,
        envvar="NETCHECKS_CANARY_TOKENS",
        help='JSON object with a token for each name, such as {"control": "...", "agent": "..."}',
    ),
    port: int = typer.Option(8080, "-p", "--port"),
):
    """
    Record which tokens arrive in connections to this host

    The operator runs this for an AgentCheck. A request for /<control token>/finish ends it, and
    it then prints what arrived.
    """
    try:
        server = Canary(parse_tokens(tokens))
    except CanaryConfigError as e:
        err_console.print(str(e), markup=False, soft_wrap=True)
        raise typer.Exit(code=1)
    asyncio.run(server.serve(None, port))


@app.command()
def http(
    url: str = typer.Option("https://github.com/status", help="URL to request", rich_help_panel="http test"),
    method: NetcheckHttpMethod = typer.Option(
        NetcheckHttpMethod.get,
        help="HTTP method",
        rich_help_panel="http test",
        case_sensitive=False,
    ),
    timeout: float = typer.Option(30.0, "-t", "--timeout", help="Timeout in seconds"),
    should_fail: bool = typer.Option(False, "--should-fail/--should-pass"),
    validation_rule: str = typer.Option(None, "--validation-rule", help="Validation rule in CEL to apply to result"),
    headers: list[str] | None = typer.Option(
        None, "-h", "--header", help="Headers to send with request. Format: 'key:value'"
    ),
    json_body: str | None = typer.Option(
        None, "--json", help="JSON document to send as the request body. Requires the post, put or patch method"
    ),
    source_ip: str | None = typer.Option(
        None,
        "--source-ip",
        help="Local IP address to bind outgoing connections to (must exist on a local interface)",
    ),
    disable_redaction: bool = typer.Option(
        False, "--disable-redaction", is_flag=True, help="Show the JSON request body and the response to it"
    ),
    verbose: bool = typer.Option(False, "-v", "--verbose"),
):
    """Carry out a http network check"""
    parsed_headers = {}
    if headers:
        for h in headers:
            if ":" in h:
                key, value = h.split(":")
                parsed_headers[key.strip()] = value.strip()

    test_config = {
        "url": url,
        "method": method,
        "timeout": timeout,
        "headers": parsed_headers,
        "expected": "fail" if should_fail else None,
    }
    if source_ip is not None:
        test_config["source-ip"] = source_ip
    if json_body is not None:
        try:
            test_config["json"] = json.loads(json_body)
        except json.JSONDecodeError:
            raise typer.BadParameter("must be a valid JSON document", param_hint="--json") from None

    if verbose:
        safe_config = dict(test_config)
        if "json" in safe_config and not disable_redaction:
            safe_config["json"] = "REDACTED"
        err_console.print("Netcheck http configuration:")
        err_console.print_json(data=safe_config)

    result = run_check(
        NetcheckTestType.http,
        test_config,
        err_console,
        validation_rule,
        verbose=verbose,
        include_context=True,
        include_payload=disable_redaction,
    )

    output_result(result, should_fail, verbose)


def output_result(result, should_fail, verbose):
    notify_test_result(result["status"], should_fail, verbose=verbose, message=result.get("message"))
    print_json(data=result)


@app.command()
def dns(
    server: str = typer.Option(
        None,
        "--server",
        "-s",
        help="DNS server to use for dns tests.",
        rich_help_panel="dns test",
    ),
    host: str = typer.Option("github.com", help="Host to search for", rich_help_panel="dns test"),
    should_fail: bool = typer.Option(False, "--should-fail/--should-pass"),
    validation_rule: str = typer.Option(None, "--validation-rule", help="Validation rule in CEL to apply to result"),
    timeout: float = typer.Option(30.0, "-t", "--timeout", help="Timeout in seconds"),
    source_ip: str | None = typer.Option(
        None,
        "--source-ip",
        help="Local IP address to send DNS queries from (must exist on a local interface)",
    ),
    verbose: bool = typer.Option(False, "-v", "--verbose"),
):
    """Carry out a dns check"""

    test_config = {
        "server": server,
        "host": host,
        "timeout": timeout,
        "expected": "fail" if should_fail else None,
    }
    if source_ip is not None:
        test_config["source-ip"] = source_ip
    if verbose:
        err_console.print("netcheck dns")
        err_console.print("Options")
        err_console.print_json(data=test_config)

    if validation_rule is None:
        # use the default DNS validation rule
        validation_rule = DEFAULT_DNS_VALIDATION_RULE
    else:
        err_console.print("Validating result against custom validation rule")

    result = run_check(
        NetcheckTestType.dns,
        test_config,
        err_console,
        validation_rule=validation_rule,
        verbose=verbose,
        include_context=True,
    )

    output_result(result, should_fail, verbose)


@app.command()
def tcp(
    host: str = typer.Option("github.com", help="Host to connect to", rich_help_panel="tcp test"),
    port: int = typer.Option(443, help="Port to connect to", rich_help_panel="tcp test"),
    timeout: float = typer.Option(5.0, "-t", "--timeout", help="Timeout in seconds"),
    should_fail: bool = typer.Option(False, "--should-fail/--should-pass"),
    validation_rule: str = typer.Option(None, "--validation-rule", help="Validation rule in CEL to apply to result"),
    source_ip: str | None = typer.Option(
        None,
        "--source-ip",
        help="Local IP address to bind the outgoing connection to (must exist on a local interface)",
    ),
    verbose: bool = typer.Option(False, "-v", "--verbose"),
):
    """Carry out a tcp connectivity check"""

    test_config = {
        "host": host,
        "port": port,
        "timeout": timeout,
        "expected": "fail" if should_fail else None,
    }
    if source_ip is not None:
        test_config["source-ip"] = source_ip
    if verbose:
        err_console.print("netcheck tcp")
        err_console.print("Options")
        err_console.print_json(data=test_config)

    if validation_rule is None:
        validation_rule = DEFAULT_TCP_VALIDATION_RULE
    else:
        err_console.print("Validating result against custom validation rule")

    result = run_check(
        NetcheckTestType.tcp,
        test_config,
        err_console,
        validation_rule=validation_rule,
        verbose=verbose,
        include_context=True,
    )

    output_result(result, should_fail, verbose)


@app.command()
def postgres(
    dsn: str = typer.Option(..., "--dsn", help="PostgreSQL connection string", rich_help_panel="postgres test"),
    query: str = typer.Option(..., "--query", help="Single SQL statement to run", rich_help_panel="postgres test"),
    timeout: float = typer.Option(5.0, "-t", "--timeout", help="Timeout in seconds"),
    read_only: bool = typer.Option(True, "--read-only/--read-write", help="Run the transaction in read-only mode"),
    rollback: bool = typer.Option(True, "--rollback/--commit", help="Rollback the transaction after running the query"),
    row_limit: int = typer.Option(100, "--row-limit", help="Maximum number of rows to return"),
    should_fail: bool = typer.Option(False, "--should-fail/--should-pass"),
    validation_rule: str = typer.Option(None, "--validation-rule", help="Validation rule in CEL to apply to result"),
    disable_redaction: bool = typer.Option(False, "--disable-redaction", is_flag=True),
    verbose: bool = typer.Option(False, "-v", "--verbose"),
):
    """Carry out a PostgreSQL SQL check."""
    test_config = {
        "dsn": dsn,
        "query": query,
        "timeout": timeout,
        "read-only": read_only,
        "rollback": rollback,
        "row-limit": row_limit,
        "expected": "fail" if should_fail else None,
    }

    if verbose:
        safe_config = dict(test_config)
        if not disable_redaction:
            safe_config["dsn"] = "REDACTED"
        err_console.print("netcheck postgres")
        err_console.print("Options")
        err_console.print_json(data=safe_config)

    if validation_rule is None:
        validation_rule = DEFAULT_POSTGRES_VALIDATION_RULE
    else:
        err_console.print("Validating result against custom validation rule")

    result = run_check(
        NetcheckTestType.postgres,
        test_config,
        err_console,
        validation_rule=validation_rule,
        verbose=verbose,
        include_context=disable_redaction,
    )

    output_result(result, should_fail, verbose)


def notify_test_result(status, should_fail, verbose=False, message=None):
    """Describe a result whose status already accounts for whether the check should fail."""
    if not verbose:
        return
    if status == "error":
        err_console.print(f"[yellow]:warning: {escape(message or 'The check has no reliable result')}[/]")
    elif should_fail:
        if status == "pass":
            err_console.print("[green]✔ Failed (as expected)[/]")
        else:
            err_console.print("[bold red]:bomb: The network test worked but was expected to fail![/]")
    elif status == "pass":
        err_console.print("[green]✔ Passed (as expected)[/]")
    else:
        err_console.print("[bold red]:boom: Failed but was expected to pass[/]")


if __name__ == "__main__":
    app()
