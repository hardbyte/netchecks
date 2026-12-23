import datetime
import json
import logging

from netcheck.checks.dns import DEFAULT_DNS_VALIDATION_RULE, dns_lookup_check
from netcheck.checks.http import (
    DEFAULT_HTTP_VALIDATION_RULE,
    NO_JSON_BODY,
    http_request_check,
    validate_http_rule,
)
from netcheck.checks.internal import internal_check
from netcheck.checks.outcome import Outcome
from netcheck.checks.postgres import (
    DEFAULT_POSTGRES_GRANTS_VALIDATION_RULE,
    DEFAULT_POSTGRES_VALIDATION_RULE,
    postgres_grants_check,
    postgres_query_check,
)
from netcheck.checks.tcp import DEFAULT_TCP_VALIDATION_RULE, tcp_check
from netcheck.context import LazyFileLoadingDict, replace_json_template, replace_template
from netcheck.validation import NetcheckConfigError, evaluate_cel_with_context
from netcheck.version import NETCHECK_VERSION, OUTPUT_JSON_VERSION

logger = logging.getLogger("netcheck.runner")


def run_from_config(
    netchecks_config: dict,
    err_console,
    verbose: bool = False,
    include_context: bool = False,
):
    if verbose:
        err_console.print(f"Loaded {len(netchecks_config['assertions'])} assertions")

    overall_results = {
        "type": "netcheck-output",
        "outputVersion": OUTPUT_JSON_VERSION,
        "metadata": {
            "creationTimestamp": datetime.datetime.now(datetime.UTC).isoformat(),
            "version": NETCHECK_VERSION,
        },
        "assertions": [],
    }

    # Load optional external contexts from the config
    context = {}
    for c in netchecks_config.get("contexts", []):
        if c["type"] == "file":
            # load the file at "path", parse it as JSON,
            # then add it to the context using its "name" as the key
            with open(c["path"], "r") as f:
                context[c["name"]] = json.load(f)
        elif c["type"] == "inline":
            # Inline contexts are processed for CEL templates
            inline_context = c["data"]
            inline_context = replace_template(inline_context, context)
            context[c["name"]] = inline_context
        elif c["type"] == "directory":
            # Return a Dict like object that lazy loads individual files
            # from the directory (with caching) and add them to the context
            context[c["name"]] = LazyFileLoadingDict(c["path"])
        else:
            logger.warning(f"Unknown context type '{c['type']}'")

    # JSON request bodies keep the types of their templated values, so they are rendered separately.
    # This happens first because replace_template modifies lists in place.
    json_bodies = {
        (i, j): replace_json_template(rule["json"], context)
        for i, assertion in enumerate(netchecks_config["assertions"])
        for j, rule in enumerate(assertion["rules"])
        if rule.get("type") == "http" and "json" in rule
    }

    # Replace any template strings in the config
    netchecks_config = replace_template(netchecks_config, context)
    for (i, j), body in json_bodies.items():
        netchecks_config["assertions"][i]["rules"][j]["json"] = body

    # Reject invalid rules before any check runs, since a request may have side effects
    for assertion in netchecks_config["assertions"]:
        for rule in assertion["rules"]:
            if rule["type"] == "http":
                try:
                    validate_http_rule(rule)
                except NetcheckConfigError as e:
                    rule_name = rule.get("name", "unnamed")
                    raise NetcheckConfigError(f"Assertion '{assertion['name']}', rule '{rule_name}': {e}") from None

    # Run each test
    for assertion in netchecks_config["assertions"]:
        assertion_results = []
        if verbose:
            err_console.print(f"Running tests for assertion '{assertion['name']}'")
        for rule in assertion["rules"]:
            result = check_individual_assertion(
                rule["type"],
                rule,
                err_console=err_console,
                validation_rule=rule.get("validation") or rule.get("validate", {}).get("pattern"),
                validation_context=context,
                verbose=verbose,
                include_context=include_context,
            )
            assertion_results.append(result)

        overall_results["assertions"].append({"name": assertion["name"], "results": assertion_results})

    return overall_results


def check_individual_assertion(
    test_type: str,
    test_config,
    err_console,
    validation_rule=None,
    validation_context=None,
    verbose=False,
    include_context=False,
    include_payload: bool | None = None,
):
    """
    Run one check and validate its result.

    `include_payload` controls whether a JSON request body, and the response to it, appear in the
    result. It defaults to `include_context`.
    """
    if include_payload is None:
        include_payload = include_context

    match test_type:
        case "dns":
            if verbose:
                err_console.print(f"DNS check looking up host '{test_config['host']}'")
            test_detail = dns_lookup_check(
                host=test_config["host"],
                server=test_config.get("server"),
                timeout=test_config.get("timeout"),
                source_ip=test_config.get("source-ip"),
            )
        case "http":
            if verbose:
                err_console.print(f"http check with url '{test_config['url']}'")
            test_detail = http_request_check(
                test_config["url"],
                test_config.get("method", "get").lower(),
                headers=test_config.get("headers"),
                timeout=test_config.get("timeout"),
                verify=test_config.get("verify-tls-cert", True),
                source_ip=test_config.get("source-ip"),
                json_body=test_config.get("json", NO_JSON_BODY),
            )
        case "tcp":
            if verbose:
                err_console.print(f"TCP check connecting to {test_config['host']}:{test_config['port']}")
            test_detail = tcp_check(
                host=test_config["host"],
                port=int(test_config["port"]),
                timeout=test_config.get("timeout", 5),
                source_ip=test_config.get("source-ip"),
            )
        case "internal":
            if verbose:
                err_console.print(f"Internal check with command '{test_config['command']}'")
            test_detail = internal_check(
                test_config.get("timeout", 5),
            )
        case "postgres":
            if verbose:
                err_console.print("Postgres check running SQL statement")
            test_detail = postgres_query_check(
                dsn=test_config["dsn"],
                query=test_config["query"],
                params=test_config.get("params"),
                timeout=test_config.get("timeout", 5),
                read_only=test_config.get("read-only", True),
                rollback=test_config.get("rollback", True),
                row_limit=test_config.get("row-limit", 100),
            )
        case "postgres-grants":
            if verbose:
                err_console.print("Postgres grants check evaluating effective privileges")
            test_detail = postgres_grants_check(
                dsn=test_config["dsn"],
                rules=test_config.get("rules", []),
                timeout=test_config.get("timeout", 5),
            )
        case _:
            logger.warning("Unhandled test type")
            raise NotImplementedError("Unknown test type")

    if "name" in test_config:
        test_detail["name"] = test_config["name"]

    uses_default_rule = validation_rule in (None, DEFAULT_HTTP_VALIDATION_RULE, DEFAULT_TCP_VALIDATION_RULE)
    if validation_rule is None:
        # use the default validation rule
        match test_type:
            case "http":
                validation_rule = DEFAULT_HTTP_VALIDATION_RULE
            case "dns":
                validation_rule = DEFAULT_DNS_VALIDATION_RULE
            case "tcp":
                validation_rule = DEFAULT_TCP_VALIDATION_RULE
            case "internal":
                validation_rule = "true"
            case "postgres":
                validation_rule = DEFAULT_POSTGRES_VALIDATION_RULE
            case "postgres-grants":
                validation_rule = DEFAULT_POSTGRES_GRANTS_VALIDATION_RULE
            case _:
                raise NotImplementedError("Unknown check type")
    elif verbose:
        err_console.print("Using custom validation rule")

    test_detail["spec"]["pattern"] = validation_rule

    logger.info(f"Validating probe result with rule: {validation_rule}")
    if validation_context is not None:
        if "data" in validation_context or "spec" in validation_context:
            raise ValueError("validation_context cannot contain a 'data' or 'spec' key")
        test_detail.update(validation_context)

    passed = evaluate_cel_with_context(test_detail, validation_rule)

    # Remove the context from the `test_detail` object
    if not include_context and validation_context is not None:
        for key in validation_context:
            if key in test_detail:
                del test_detail[key]

    # Strip out known sensitive fields
    if not include_context:
        for field in ("headers", "dsn", "password", "params", "connection"):
            if field in test_detail["spec"]:
                test_detail["spec"][field] = "REDACTED"
            if field in test_detail["data"]:
                test_detail["data"][field] = "REDACTED"

    # A response can echo the request body, so both are redacted together
    if not include_payload and "json" in test_detail["spec"]:
        test_detail["spec"]["json"] = "REDACTED"
        data = test_detail["data"]
        for field in ("headers", "body"):
            if field in data:
                data[field] = "REDACTED"
        # Once a server has responded, the error can quote its reason phrase or a redirect URL
        if "exception" in data and data.get("outcome") == Outcome.reached:
            data["exception"] = f"{data['exception-type']} (details REDACTED)"

    logger.info(f"Probe result: {test_detail}")

    if test_config.get("expected") == "fail":
        status, message = _status_when_expected_to_fail(
            test_detail["data"], passed, uses_default_rule, test_type
        )
        test_detail["status"] = status
        if message is not None:
            test_detail["message"] = message
    else:
        test_detail["status"] = "pass" if passed else "fail"

    return test_detail


def _status_when_expected_to_fail(
    data: dict, passed: bool, uses_default_rule: bool, check_type: str | None = None
) -> tuple[str, str | None]:
    """
    Decide the status of an `expected: fail` rule, with a message when the reason isn't obvious.

    Without a custom validation rule, `expected: fail` asserts that the destination is blocked, so
    any response is a failure. A custom rule states what must not be true, so it is only inverted.
    Probes that don't report an outcome (e.g. internal) are always inverted.
    """
    if passed:
        return "fail", None

    outcome = data.get("outcome")
    if outcome == Outcome.inconclusive:
        reason = data.get("exception") or data.get("error")
        if data.get("sqlstate"):
            # The server answered and rejected the statement, so the check says nothing about
            # whether the destination is blocked; the error is the check's, not the path's.
            return "error", (
                f"The server answered with an error (SQLSTATE {data['sqlstate']}), "
                f"which does not show the destination is blocked: {reason}"
            )
        return "error", f"Inconclusive, could not tell whether the destination is blocked: {reason}"
    if outcome == Outcome.reached and uses_default_rule:
        if check_type in ("postgres", "postgres-grants"):
            # These rules assert that a query or a privilege is refused. A server that
            # rejected it answered us, which is what the rule expects.
            return "pass", None
        detail = f"HTTP status {data['status-code']}" if "status-code" in data else data.get("exception")
        return "fail", f"Expected the destination to be blocked, but it was reached: {detail}"
    return "pass", None
