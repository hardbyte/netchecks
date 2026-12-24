import json
import os
import time

import pytest

from .helpers import get, kubectl, network_assertion, tcp_rule, wait_for_reason, wait_until

# The labels Helm charts put on pods, which network policies often select on
LABELS = {"app.kubernetes.io/name": "storefront", "app.kubernetes.io/instance": "shop"}
REF = {"kind": "Deployment", "name": "storefront"}


def reconcile_now(namespace, *names):
    """Trigger a reconcile instead of waiting for the next one, which can take a minute."""
    for name in names:
        kubectl(f"annotate networkassertion/{name} -n {namespace} --overwrite reconcile-at={time.time_ns()}")


def deployment(namespace, **pod_spec):
    return {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": "storefront", "namespace": namespace},
        "spec": {
            # Only its pod template matters
            "replicas": 0,
            "selector": {"matchLabels": LABELS},
            "template": {
                "metadata": {"labels": LABELS, "annotations": {"example.com/team": "shop"}},
                "spec": {"containers": [{"name": "main", "image": "storefront"}], **pod_spec},
            },
        },
    }


def report_result(namespace, assertion, rule):
    results = get(namespace, f"policyreport/{assertion}")["results"]
    return next(result for result in results if result["policy"] == rule)


def test_probe_takes_on_the_identity_of_a_workload(netchecks, k8s_namespace):
    one_time = network_assertion(k8s_namespace, "like-storefront", [tcp_rule()], workloadRef=REF)
    scheduled = network_assertion(
        k8s_namespace, "like-storefront-scheduled", [tcp_rule()], workloadRef=REF, schedule="0 0 1 1 *"
    )
    kubectl("apply -f -", [one_time, scheduled])
    for name in ("like-storefront", "like-storefront-scheduled"):
        wait_for_reason(k8s_namespace, name, "WorkloadNotFound")
    assert kubectl(f"get job/like-storefront cronjob/like-storefront-scheduled -n {k8s_namespace} --ignore-not-found") == ""

    workload = deployment(k8s_namespace, dnsConfig={"options": [{"name": "ndots", "value": "2"}]})
    kubectl("apply -f -", workload)
    reconcile_now(k8s_namespace, "like-storefront", "like-storefront-scheduled")
    wait_for_reason(k8s_namespace, "like-storefront", "ProbeComplete")
    wait_for_reason(k8s_namespace, "like-storefront-scheduled", "Progressing")
    kubectl(f"create job manual-run -n {k8s_namespace} --from=cronjob/like-storefront-scheduled")
    wait_for_reason(k8s_namespace, "like-storefront-scheduled", "ProbeComplete")

    selector = ",".join(f"{key}={value}" for key, value in LABELS.items())
    pods = get(k8s_namespace, f"pods -l {selector}")["items"]
    assert {pod["metadata"]["labels"]["netchecks.io/assertion"] for pod in pods} == {
        "like-storefront",
        "like-storefront-scheduled",
    }
    for pod in pods:
        assert pod["metadata"]["annotations"]["example.com/team"] == "shop"
        assert pod["spec"]["dnsConfig"] == {"options": [{"name": "ndots", "value": "2"}]}

    kubectl("delete --timeout=30s -f -", [one_time, scheduled, workload])


def test_control_fails_when_the_destination_is_down(netchecks, k8s_namespace):
    # Nothing listens on this port, so the check is blocked and its control fails.
    down = {"host": "kubernetes.default.svc", "port": 9999, "timeout": 3}
    assertions = [
        network_assertion(
            k8s_namespace,
            "destination-down",
            [tcp_rule("blocked", expected="fail", control={"assertion": "control-down", "rule": "reachable"}, **down)],
        ),
        network_assertion(k8s_namespace, "control-down", [tcp_rule("reachable", **down)]),
    ]
    kubectl("apply -f -", assertions)
    wait_for_reason(k8s_namespace, "control-down", "ProbeComplete")
    status = wait_for_reason(k8s_namespace, "destination-down", "ProbeComplete")
    assert status["summary"] == {"error": 1}

    reconcile_now(k8s_namespace, "destination-down")
    wait_until(
        lambda: "result is `fail`" in report_result(k8s_namespace, "destination-down", "blocked")["message"],
        "the control's failure to be reported",
    )
    result = report_result(k8s_namespace, "destination-down", "blocked")
    assert result["result"] == "error"
    assert json.loads(result["properties"]["control"])["satisfied"] is False

    kubectl("delete --timeout=30s -f -", assertions)


@pytest.mark.skipif(os.getenv("INCLUDE_CILIUM_TESTS") is None, reason="Needs network policies to be enforced")
def test_blocked_workload_with_a_satisfied_control(netchecks, k8s_namespace):
    # An IP address, because the policy blocks DNS as well
    destination = {"host": get("default", "service/kubernetes")["spec"]["clusterIP"], "port": 443}
    policy = {
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "storefront", "namespace": k8s_namespace},
        "spec": {"podSelector": {"matchLabels": LABELS}, "policyTypes": ["Egress"], "egress": []},
    }
    kubectl("apply -f -", [policy, deployment(k8s_namespace)])
    time.sleep(5)

    control = {"assertion": "api-is-up", "rule": "reachable"}
    blocked = tcp_rule("api-blocked", expected="fail", control=control, **destination)
    assertions = [
        network_assertion(k8s_namespace, "api-is-up", [tcp_rule("reachable", **destination)]),
        network_assertion(k8s_namespace, "storefront-egress", [blocked], workloadRef=REF),
    ]
    kubectl("apply -f -", assertions)
    wait_for_reason(k8s_namespace, "api-is-up", "ProbeComplete")
    wait_for_reason(k8s_namespace, "storefront-egress", "ProbeComplete")

    reconcile_now(k8s_namespace, "storefront-egress")
    wait_until(
        lambda: report_result(k8s_namespace, "storefront-egress", "api-blocked")["result"] == "pass",
        "the control to be satisfied",
    )
    result = report_result(k8s_namespace, "storefront-egress", "api-blocked")
    evidence = json.loads(result["properties"]["control"])
    assert evidence["satisfied"] is True
    assert evidence["result"] == "pass"

    kubectl("delete --timeout=30s -f -", [*assertions, policy, deployment(k8s_namespace)])
