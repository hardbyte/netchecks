import json
import time

import pytest

from .conftest import IMAGE_TAG
from .helpers import kubectl, wait_until

IMAGE = f"ghcr.io/hardbyte/netchecks:{IMAGE_TAG}"
API_SERVER = {"name": "k8s-api", "tcp": {"host": "kubernetes.default.svc", "port": 443}}


def deployment(namespace, name, replicas=0, **container):
    labels = {"app": name}
    return {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {
            "replicas": replicas,
            "selector": {"matchLabels": labels},
            "template": {
                "metadata": {"labels": labels},
                "spec": {"containers": [{"name": "main", "image": IMAGE, **container}]},
            },
        },
    }


def database(namespace):
    """A server that only accepts connections from pods with the label app=orders."""
    server = deployment(namespace, "db", replicas=1, command=["python", "-m", "http.server", "5432"])
    service = {
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "db", "namespace": namespace},
        "spec": {"selector": {"app": "db"}, "ports": [{"port": 5432}]},
    }
    policy = {
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "db", "namespace": namespace},
        "spec": {
            "podSelector": {"matchLabels": {"app": "db"}},
            "ingress": [{"from": [{"podSelector": {"matchLabels": {"app": "orders"}}}]}],
        },
    }
    return [server, service, policy]


def source(namespace, name, kind="Deployment"):
    return {"name": name, "namespace": namespace, "workloadRef": {"kind": kind, "name": name}}


def network_matrix(name, sources, destinations, **spec):
    return {
        "apiVersion": "netchecks.io/v1alpha1",
        "kind": "NetworkMatrix",
        "metadata": {"name": name},
        "spec": {"sources": sources, "destinations": destinations, **spec},
    }


def get_cluster_wide(resource):
    return json.loads(kubectl(f"get {resource} -o json"))


def wait_for_ready(name, status, reason, timeout=120):
    """Wait until the Ready condition is about the current spec and as given, then return the matrix."""
    matrix = {}

    def is_as_expected():
        nonlocal matrix
        matrix = get_cluster_wide(f"networkmatrix/{name}")
        for condition in matrix.get("status", {}).get("conditions", []):
            if condition["type"] == "Ready":
                return (
                    condition["observedGeneration"] == matrix["metadata"]["generation"]
                    and (condition["status"], condition["reason"]) == (status, reason)
                    and matrix
                )

    try:
        return wait_until(is_as_expected, reason, timeout)
    except AssertionError:
        raise AssertionError(f"{name} did not reach {reason}, last status: {matrix.get('status')}") from None


def condition(matrix, kind):
    return next(c["status"] for c in matrix["status"]["conditions"] if c["type"] == kind)


def results(name):
    report = get_cluster_wide(f"clusterpolicyreport/{name}")
    return {(result["rule"], result["policy"]): result for result in report["results"]}


def jobs(namespace, name):
    return json.loads(kubectl(f"get jobs -n {namespace} -l netchecks.io/matrix={name} -o json"))["items"]


def test_survey_shows_which_workloads_can_reach_what(netchecks, k8s_namespace):
    workloads = [deployment(k8s_namespace, "storefront"), deployment(k8s_namespace, "orders")]
    kubectl("apply -f -", [*workloads, *database(k8s_namespace)])
    kubectl(f"rollout status deployment/db -n {k8s_namespace} --timeout=60s")

    sources = [source(k8s_namespace, name) for name in ("storefront", "orders")]
    host = f"db.{k8s_namespace}.svc"
    destinations = [
        {"name": "db", "tcp": {"host": host, "port": 5432}, "timeoutSeconds": 2},
        {"name": "db-http", "http": {"url": f"http://{host}:5432/missing?token=secret"}, "timeoutSeconds": 2},
        {"name": "typo", "tcp": {"host": f"typo.{k8s_namespace}.svc", "port": 5432}},
    ]
    missing = source(k8s_namespace, "missing", kind="StatefulSet")
    kubectl("apply -f -", network_matrix("survey", [*sources, missing], destinations))

    # A source that can't be checked doesn't keep the others from getting results
    matrix = wait_for_ready("survey", "False", "SourcesFailed")
    assert matrix["status"]["summary"] == {"pass": 0, "fail": 0, "warn": 2, "error": 3, "skip": 4, "unproven": 0}
    assert condition(matrix, "UndeclaredAccess") == "True"
    # The database isn't a source
    [complete] = [c for c in matrix["status"]["conditions"] if c["type"] == "SourcesComplete"]
    assert complete["status"] == "False"
    assert f"Deployment {k8s_namespace}/db" in complete["message"]
    cells = results("survey")
    assert {cell: result["result"] for cell, result in cells.items()} == {
        ("storefront", "db"): "skip",
        ("storefront", "db-http"): "skip",
        ("storefront", "typo"): "skip",
        ("orders", "db"): "warn",
        ("orders", "db-http"): "warn",
        ("orders", "typo"): "skip",
        ("missing", "db"): "error",
        ("missing", "db-http"): "error",
        ("missing", "typo"): "error",
    }
    assert cells["storefront", "db"]["properties"]["outcome"] == "blocked"
    assert cells["storefront", "typo"]["properties"]["outcome"] == "inconclusive"
    assert cells["orders", "db-http"]["properties"]["statusCode"] == "404"
    assert "secret" not in json.dumps(list(cells.values()))
    assert cells["orders", "db"]["resources"] == [
        {"apiVersion": "apps/v1", "kind": "Deployment", "namespace": k8s_namespace, "name": "orders"}
    ]

    def finished_pods():
        pods = json.loads(kubectl(f"get pods -n {k8s_namespace} -l netchecks.io/matrix=survey -o json"))["items"]
        return pods if all("app" not in pod["metadata"]["labels"] for pod in pods) else None

    pods = wait_until(finished_pods, "the labels of the workloads to be removed")
    assert len(pods) == 2
    for pod in pods:
        assert not any("kube-api-access" in volume["name"] for volume in pod["spec"]["volumes"])

    # Editing the matrix starts another round, whose Jobs replace those of earlier ones
    first_round = {job["metadata"]["name"] for job in jobs(k8s_namespace, "survey")}
    kubectl("apply -f -", network_matrix("survey", sources, destinations[2:]))
    matrix = wait_for_ready("survey", "True", "RoundComplete")
    # Nobody can say who reaches a name that doesn't resolve
    assert condition(matrix, "UndeclaredAccess") == "Unknown"
    assert set(results("survey")) == {("storefront", "typo"), ("orders", "typo")}

    def only_the_last_round_is_left():
        names = {job["metadata"]["name"] for job in jobs(k8s_namespace, "survey")}
        return len(names) == 2 and not names & first_round

    wait_until(only_the_last_round_is_left, "the Jobs of the first round to be deleted")

    kubectl("delete networkmatrix/survey --timeout=30s")
    wait_until(lambda: not jobs(k8s_namespace, "survey"), "the Jobs to be deleted along with the matrix")
    kubectl("delete --timeout=60s -f -", [*workloads, *database(k8s_namespace)])


def test_declared_access_is_verified(netchecks, k8s_namespace):
    workloads = [deployment(k8s_namespace, name) for name in ("orders", "storefront", "reports")]
    db = database(k8s_namespace)
    kubectl("apply -f -", [*workloads, *db])
    kubectl(f"rollout status deployment/db -n {k8s_namespace} --timeout=60s")
    sources = [source(k8s_namespace, name) for name in ("orders", "storefront", "reports")]
    destination = {
        "name": "db",
        "tcp": {"host": f"db.{k8s_namespace}.svc", "port": 5432},
        "timeoutSeconds": 2,
        "allowFrom": ["orders"],
    }

    def judge(status, reason, timeout_seconds, **fields):
        """Apply a matrix and return its results. A different timeout makes sure that there is a new round."""
        changed = {**destination, "timeoutSeconds": timeout_seconds, **fields}
        kubectl("apply -f -", network_matrix("declared", sources, [changed]))
        matrix = wait_for_ready("declared", "True", "RoundComplete")
        [verified] = [c for c in matrix["status"]["conditions"] if c["type"] == "Verified"]
        assert (verified["status"], verified["reason"]) == (status, reason)
        return {rule: result for (rule, _), result in results("declared").items()}

    def outcomes(cells):
        return {name: cell["result"] for name, cell in cells.items()}

    # Declare one access at a time, then deny the rest
    cells = judge("True", "ChecksPassed", 2, denyFrom=["storefront"])
    assert outcomes(cells) == {"orders": "pass", "storefront": "pass", "reports": "skip"}
    assert cells["storefront"]["properties"]["provenBy"] == "orders"
    cells = judge("True", "ChecksPassed", 2, unlistedSources="Deny")
    assert outcomes(cells) == {"orders": "pass", "storefront": "pass", "reports": "pass"}

    # Without the policy, everything can reach the database
    policy = db[-1]
    kubectl("delete --timeout=30s -f -", policy)
    cells = judge("False", "ChecksFailed", 3, denyFrom=["storefront"])
    assert outcomes(cells) == {"orders": "pass", "storefront": "fail", "reports": "warn"}

    # If the database is down, a blocked connection says nothing about the policy
    kubectl("apply -f -", policy)
    kubectl(f"scale deployment/db -n {k8s_namespace} --replicas=0")
    kubectl(f"wait pod -n {k8s_namespace} -l app=db --for=delete --timeout=60s")
    cells = judge("False", "ChecksFailed", 2, unlistedSources="Deny")
    assert outcomes(cells) == {"orders": "fail", "storefront": "error", "reports": "error"}
    assert "could be down" in cells["storefront"]["message"]
    fields = {"allowFrom": [], "unlistedSources": "Deny", "withoutControl": "It is switched off."}
    cells = judge("True", "ChecksPassed", 2, **fields)
    assert outcomes(cells) == {"orders": "pass", "storefront": "pass", "reports": "pass"}
    assert cells["orders"]["properties"]["unproven"] == "It is switched off."

    kubectl("delete networkmatrix/declared --timeout=30s")
    kubectl("delete --timeout=60s -f -", [*workloads, *db])


def test_access_that_is_allowed_late_is_not_blocked(netchecks, k8s_namespace):
    """A network plugin can isolate a new pod before it applies the rules that allow its traffic."""
    workload = deployment(k8s_namespace, "late")
    db = database(k8s_namespace)
    kubectl("apply -f -", [workload, *db])
    kubectl(f"rollout status deployment/db -n {k8s_namespace} --timeout=60s")
    destination = {"name": "db", "tcp": {"host": f"db.{k8s_namespace}.svc", "port": 5432}, "timeoutSeconds": 1}
    kubectl("apply -f -", network_matrix("late", [source(k8s_namespace, "late")], [destination]))

    def is_running():
        pods = json.loads(kubectl(f"get pods -n {k8s_namespace} -l netchecks.io/matrix=late -o json"))["items"]
        return [pod for pod in pods if pod["status"]["phase"] == "Running"]

    wait_until(is_running, "the probe to start", timeout=60)
    # The probe waits 5 seconds before the first attempt, and another 10 before the second
    time.sleep(9)
    policy = db[-1]
    policy["spec"]["ingress"] = [{}]
    kubectl("apply -f -", policy)

    wait_for_ready("late", "True", "RoundComplete")
    properties = results("late")["late", "db"]["properties"]
    assert (properties["outcome"], properties["attempts"]) == ("reached", "2")

    kubectl("delete networkmatrix/late --timeout=30s")
    kubectl("delete --timeout=60s -f -", [workload, *db])


def test_finished_probes_lose_their_labels_without_a_report(netchecks, k8s_namespace):
    other_report = {
        "apiVersion": "wgpolicyk8s.io/v1alpha2",
        "kind": "ClusterPolicyReport",
        "metadata": {"name": "taken"},
    }
    kubectl("apply -f -", [other_report, deployment(k8s_namespace, "orders")])
    kubectl("apply -f -", network_matrix("taken", [source(k8s_namespace, "orders")], [API_SERVER]))
    wait_for_ready("taken", "False", "ReportFailed")

    def labels_are_reset():
        pods = json.loads(kubectl(f"get pods -n {k8s_namespace} -l netchecks.io/matrix=taken -o json"))["items"]
        return pods and all("app" not in pod["metadata"]["labels"] for pod in pods)

    wait_until(labels_are_reset, "the labels of the workload to be removed")
    kubectl("delete --timeout=60s networkmatrix/taken clusterpolicyreport/taken")


def test_rounds_follow_changes_to_the_matrix(netchecks, k8s_namespace):
    workload = deployment(k8s_namespace, "client")
    kubectl("apply -f -", workload)
    sources = [source(k8s_namespace, "client")]

    kubectl("apply -f -", network_matrix("changing", sources, [API_SERVER], suspend=True))
    wait_for_ready("changing", "Unknown", "Suspended")
    assert jobs(k8s_namespace, "changing") == []

    kubectl("apply -f -", network_matrix("changing", sources, [API_SERVER], schedule="often"))
    wait_for_ready("changing", "False", "InvalidSchedule")
    assert jobs(k8s_namespace, "changing") == []

    kubectl("apply -f -", network_matrix("changing", sources, [API_SERVER], schedule="0 0 1 1 *"))
    [job] = wait_until(lambda: jobs(k8s_namespace, "changing"), "the first round to start")
    # A Job that disappears is started again as part of the same round
    kubectl(f"delete job/{job['metadata']['name']} -n {k8s_namespace} --timeout=30s")
    matrix = wait_for_ready("changing", "True", "RoundComplete")
    assert list(results("changing")) == [("client", "k8s-api")]

    # A new schedule doesn't make the results outdated
    last_round = matrix["status"]["lastRound"]
    kubectl("apply -f -", network_matrix("changing", sources, [API_SERVER], schedule="0 0 2 1 *"))
    matrix = wait_for_ready("changing", "True", "RoundComplete")
    assert matrix["status"]["lastRound"] == last_round
    assert "currentRound" not in matrix["status"]

    assert matrix["status"]["nextRoundTime"].endswith("-01-02T00:00:00Z")

    # A request starts one round
    kubectl("annotate networkmatrix/changing netchecks.io/run-requested-at=now")

    def requested_round():
        status = get_cluster_wide("networkmatrix/changing")["status"]
        return "currentRound" not in status and status["lastRound"] != last_round and status

    status = wait_until(requested_round, "the requested round to finish")
    assert status["lastRunRequest"] == "now"
    assert status["nextRoundTime"] == matrix["status"]["nextRoundTime"]

    kubectl("delete networkmatrix/changing --timeout=30s")
    kubectl("delete --timeout=30s -f -", workload)


@pytest.mark.parametrize(
    "destination,message",
    [
        ({"name": "both", "tcp": API_SERVER["tcp"], "http": {"url": "http://a"}}, "exactly one of tcp and http"),
        ({"name": "neither"}, "exactly one of tcp and http"),
        ({**API_SERVER, "allowFrom": ["unknown"]}, "can only list names from sources"),
        ({**API_SERVER, "allowFrom": ["client"], "denyFrom": ["client"]}, "both allowFrom and denyFrom"),
        ({**API_SERVER, "denyFrom": ["client"]}, "withoutControl"),
        ({**API_SERVER, "unlistedSources": "Deny"}, "withoutControl"),
        ({**API_SERVER, "allowFrom": ["client"], "withoutControl": "Why"}, "can't be combined"),
        ({"name": "file", "http": {"url": "file:///etc/passwd"}}, "should match"),
        ({"name": "template", "tcp": {"host": "{{ a }}", "port": 1}}, "should match"),
    ],
    ids=lambda value: "" if isinstance(value, dict) else value.replace(" ", "-"),
)
def test_invalid_destinations_are_rejected(netchecks, k8s_namespace, destination, message):
    with pytest.raises(AssertionError, match=message):
        kubectl("create -f -", network_matrix("invalid", [source(k8s_namespace, "client")], [destination]))
