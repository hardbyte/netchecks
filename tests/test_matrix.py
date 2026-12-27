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
        "annotations": {
            "team": "shop",
            "kubectl.kubernetes.io/last-applied-configuration": "{}",
            "netchecks.io/run-requested-at": "1",
        },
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
    return CliRunner().invoke(app, ["matrix", "baseline"], input=items)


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


@pytest.mark.parametrize("command", [["baseline"], ["show"], ["new", "shop"]])
@pytest.mark.parametrize("text", ["", "[]", "null", "kind: List"])
def test_unusable_input_is_refused(command, text):
    output = CliRunner().invoke(app, ["matrix", *command], input=text)
    assert output.exit_code == 1
    assert output.stderr.startswith("The input ")


def workload(kind, namespace, name, **pod_spec):
    return {
        "kind": kind,
        "metadata": {"namespace": namespace, "name": name},
        "spec": {"template": {"spec": {"containers": [], **pod_spec}}},
    }


def service(namespace, name, *ports, **spec):
    metadata = {"namespace": namespace, "name": name}
    return {"kind": "Service", "metadata": metadata, "spec": {"ports": list(ports), **spec}}


def create(items, *options):
    return CliRunner().invoke(app, ["matrix", "new", "shop", *options], input=json.dumps({"items": items}))


def test_new_matrix_has_every_workload_and_tcp_port():
    items = [
        workload("Deployment", "web", "storefront"),
        workload("StatefulSet", "orders", "db.main"),
        workload("Deployment", "orders", "worker"),
        workload("DaemonSet", "orders", "worker"),
        workload("Deployment", "web", "worker"),
        workload("DaemonSet", "web", "node-agent", hostNetwork=True),
        workload("Deployment", "other", "ignored"),
        service("orders", "db", {"port": 5432, "protocol": "TCP"}),
        service("orders", "headless", {"port": 80, "targetPort": 8080}, clusterIP="None"),
        service("orders", "named", {"port": 80, "targetPort": "http"}, clusterIP="None"),
        service("web", "api", {"name": "http", "port": 80, "targetPort": 8080}, {"name": "admin", "port": 81}),
        service("web", "dns", {"port": 53, "protocol": "UDP"}),
        service("web", "external", type="ExternalName"),
    ]
    output = create(items, "-n", "web", "-n", "orders")
    assert output.exit_code == 0, output.stderr
    manifest = yaml.safe_load(output.stdout)
    assert manifest["metadata"] == {"name": "shop"}
    sources = {
        s["name"]: (s["namespace"], s["workloadRef"]["kind"], s["workloadRef"]["name"])
        for s in manifest["spec"]["sources"]
    }
    assert sources == {
        "db-main": ("orders", "StatefulSet", "db.main"),
        "worker-daemonset": ("orders", "DaemonSet", "worker"),
        "orders-worker-deployment": ("orders", "Deployment", "worker"),
        "web-worker": ("web", "Deployment", "worker"),
        "storefront": ("web", "Deployment", "storefront"),
    }
    destinations = {d["name"]: (d["tcp"]["host"], d["tcp"]["port"]) for d in manifest["spec"]["destinations"]}
    assert destinations == {
        "db": ("db.orders.svc", 5432),
        "headless": ("headless.orders.svc", 8080),
        "named": ("named.orders.svc", 80),
        "api-http": ("api.web.svc", 80),
        "api-admin": ("api.web.svc", 81),
    }
    for note in (
        "DaemonSet web/node-agent",
        "Service web/dns",
        "Service web/external",
        "Check the port of Service orders/named",
    ):
        assert note in output.stderr


def test_new_matrix_that_the_cluster_would_reject_is_refused():
    client = workload("Deployment", "web", "client")
    many = [service("web", f"service-{number}", {"port": 80}) for number in range(51)]
    output = create([client, *many])
    assert output.exit_code == 1
    assert "1 sources and 51 destinations are too many" in output.stderr
    assert "no Services with a TCP port in web" in create([client], "-n", "web").stderr


def test_long_names_are_shortened():
    # Shortening one of them must not give it the name of another
    names = ["a" * 35 + "-3", "a" * 35 + "-4", "a" * 60 + "1", "a" * 60 + "2"]
    items = [*(workload("Deployment", "web", name) for name in names), service("web", "db", {"port": 1})]
    sources = yaml.safe_load(create(items).stdout)["spec"]["sources"]
    assert len({source["name"] for source in sources}) == len(names)
    assert all(len(source["name"]) <= 40 for source in sources)
    assert [source["workloadRef"]["name"] for source in sources] == names


def show(report, columns=80):
    return CliRunner().invoke(app, ["matrix", "show"], input=json.dumps(report), env={"COLUMNS": str(columns)})


GRID_REPORT = {
    **REPORT,
    "results": [
        {**result("db", "orders", "pass", "reached"), "message": "ok"},
        {**result("metadata", "orders", "warn", "reached"), "message": "reached"},
        {**result("db", "web", "fail", "reached"), "message": "Must not reach it."},
        {**result("metadata", "web", "skip", "inconclusive"), "message": "unclear"},
        {**result("db", "gone", "error"), "message": "No such Deployment."},
        {**result("metadata", "gone", "error"), "message": "No such Deployment."},
    ],
}


def test_results_are_shown_as_a_grid():
    output = show(GRID_REPORT)
    assert output.exit_code == 0, output.stderr
    assert (
        output.stdout
        == """Checks started at 2026-01-01 00:00 UTC

        db       metadata
orders  pass     reached
web     fail     unclear
gone    error    error

fail web to db: Must not reach it.
error gone: No such Deployment.
"""
    )
    # The command for the baseline returns a list
    assert show({"kind": "List", "items": [MATRIX, GRID_REPORT]}).stdout == output.stdout


def test_columns_are_numbered_if_their_names_do_not_fit():
    output = show(GRID_REPORT, columns=20)
    assert "  1  db\n  2  metadata\n" in output.stdout
    assert "\n        1        2\norders  pass     reached\n" in output.stdout
