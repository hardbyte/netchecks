import copy
import json

import pytest
import yaml
from typer.testing import CliRunner

from netcheck.cli import app


def source(name):
    return {"name": name, "namespace": "shop", "workloadRef": {"kind": "Deployment", "name": name}}


def result(destination, name, status, outcome=None):
    properties = {"outcome": outcome} if outcome else {}
    return {"policy": destination, "rule": name, "result": status, "properties": properties}


MATRIX = {
    "apiVersion": "netchecks.io/v1alpha1",
    "kind": "NetworkMatrix",
    "metadata": {
        "name": "shop",
        "uid": "1",
        "generation": 3,
        "annotations": {"team": "shop", "kubectl.kubernetes.io/last-applied-configuration": "{}"},
    },
    "spec": {
        "schedule": "@hourly",
        "sources": [source("web"), source("orders"), source("gone")],
        "destinations": [
            {"name": "db", "tcp": {"host": "db", "port": 1}, "allowFrom": ["gone"], "unlistedSources": "Report"},
            {"name": "api", "http": {"url": "http://api"}},
            {"name": "metadata", "tcp": {"host": "169.254.169.254", "port": 80}, "withoutControl": "Nobody"},
        ],
    },
    "status": {
        "conditions": [{"type": "Ready", "status": "False", "reason": "SourcesFailed", "observedGeneration": 3}],
        "lastRound": {"startTime": "2026-01-01T00:00:00Z", "specHash": "abc"},
    },
}
REPORT = {
    "kind": "ClusterPolicyReport",
    "metadata": {"name": "shop", "annotations": {"netchecks.io/round": "1767225600-abc"}},
    "results": [
        result("db", "orders", "warn", "reached"),
        result("db", "web", "warn", "reached"),
        result("db", "gone", "error"),
        result("api", "web", "skip", "blocked"),
        result("api", "orders", "fail", "reached"),
        result("metadata", "web", "warn", "reached"),
    ],
}


def baseline(matrix=MATRIX, report=REPORT):
    items = json.dumps({"kind": "List", "items": [matrix, report]})
    return CliRunner().invoke(app, ["matrix-baseline"], input=items)


def test_access_that_was_found_is_added_to_the_manifest():
    output = baseline()
    assert output.exit_code == 0, output.stderr
    manifest = yaml.safe_load(output.stdout)
    assert manifest["metadata"] == {"name": "shop", "annotations": {"team": "shop"}}
    assert "status" not in manifest
    destinations = manifest["spec"].pop("destinations")
    assert manifest["spec"] == {key: value for key, value in MATRIX["spec"].items() if key != "destinations"}

    db, api, metadata = destinations
    assert db == {**MATRIX["spec"]["destinations"][0], "allowFrom": ["gone", "web", "orders"]}
    # Access that is declared to be wrong stays that way
    assert [api, metadata] == MATRIX["spec"]["destinations"][1:]
    assert "db: added web, orders" in output.stderr
    assert "metadata: left alone" in output.stderr
    assert "No results for gone" in output.stderr


def test_nothing_changes_without_undeclared_access():
    output = baseline(report={**REPORT, "results": []})
    assert yaml.safe_load(output.stdout)["spec"] == MATRIX["spec"]
    assert "no undeclared access" in output.stderr


def edited(change):
    matrix = copy.deepcopy(MATRIX)
    change(matrix)
    return matrix


@pytest.mark.parametrize(
    "matrix,report,message",
    [
        (edited(lambda m: m["metadata"].update(generation=4)), REPORT, "current spec"),
        (
            edited(lambda m: m["status"]["conditions"][0].update(status="Unknown", reason="Progressing")),
            REPORT,
            "current spec",
        ),
        (edited(lambda m: m["status"]["conditions"][0].update(reason="InvalidSchedule")), REPORT, "current spec"),
        (edited(lambda m: m["status"]["conditions"][0].update(reason="ReportFailed")), REPORT, "current spec"),
        (edited(lambda m: m.pop("status")), REPORT, "current spec"),
        (edited(lambda m: m["status"]["lastRound"].update(specHash="new")), REPORT, "last round"),
        (REPORT, REPORT, "one NetworkMatrix"),
        (MATRIX, MATRIX, "one NetworkMatrix"),
    ],
    ids=["edited", "running", "invalid-schedule", "report-failed", "new", "stale-report", "no-matrix", "two-matrices"],
)
def test_results_that_are_not_about_the_matrix_are_refused(matrix, report, message):
    output = baseline(matrix, report)
    assert output.exit_code == 1
    assert message in output.stderr
    assert output.stdout == ""


@pytest.mark.parametrize("text", ["", "[]", "null", "kind: List"])
def test_unusable_input_is_refused(text):
    output = CliRunner().invoke(app, ["matrix-baseline"], input=text)
    assert output.exit_code == 1
    assert "Can't create a baseline" in output.stderr
