import json
from datetime import datetime

from pytest import fixture

from .helpers import get, kubectl, network_assertion, tcp_rule, wait_for_reason, wait_until


@fixture()
def restricted_namespace(k8s_namespace):
    name = f"{k8s_namespace}-restricted"
    kubectl(f"create namespace {name}")
    kubectl(f"label namespace {name} pod-security.kubernetes.io/enforce=restricted")
    yield name
    kubectl(f"delete namespace {name} --timeout=60s")


def test_probe_runs_in_a_restricted_namespace(netchecks, restricted_namespace):
    kubectl(
        f"create configmap expected-data -n {restricted_namespace} --from-literal=port=443",
    )
    rules = [
        tcp_rule("from-config", port="{{ expected.port }}"),
        {
            "name": "k8s-version",
            "type": "http",
            "url": "https://kubernetes.default.svc/version",
            "verify-tls-cert": False,
        },
        {"name": "cluster-dns", "type": "dns", "host": "kubernetes.default.svc.cluster.local"},
    ]
    context = [{"name": "expected", "configMap": {"name": "expected-data"}}]
    kubectl("apply -f -", network_assertion(restricted_namespace, "restricted", rules, context=context))

    status = wait_for_reason(restricted_namespace, "restricted", "ProbeComplete")
    assert status["summary"] == {"pass": 3}


def test_probe_waits_for_network_policies_before_its_first_check(netchecks, k8s_namespace):
    assertion = network_assertion(k8s_namespace, "delayed", [tcp_rule()])
    kubectl("apply -f -", assertion)
    wait_for_reason(k8s_namespace, "delayed", "ProbeComplete")
    [pod] = get(k8s_namespace, "pods -l netchecks.io/assertion=delayed")["items"]
    # Some network plugins only apply policies once the container has started
    started = datetime.fromisoformat(pod["status"]["containerStatuses"][0]["state"]["terminated"]["startedAt"])
    [result] = get(k8s_namespace, "policyreport/delayed")["results"]
    checked = datetime.fromisoformat(json.loads(result["properties"]["data"])["startTimestamp"])
    assert (checked - started).total_seconds() >= 5

    kubectl("delete --timeout=30s -f -", assertion)


def test_services_do_not_route_to_probe_pods(netchecks, k8s_namespace):
    """A probe with a workload's labels is selected by its Services, but must not receive traffic."""
    labels = {"app": "stand-in"}
    service = {
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": "stand-in", "namespace": k8s_namespace},
        "spec": {"selector": labels, "ports": [{"port": 80}]},
    }
    # Packets to this documentation range go unanswered, which keeps the probe running for a while
    rules = [tcp_rule(f"slow-{i}", host="192.0.2.1", port=9, timeout=5, expected="fail") for i in range(3)]
    assertion = network_assertion(k8s_namespace, "stand-in", rules, template={"metadata": {"labels": labels}})
    kubectl("apply -f -", [service, assertion])

    seen_while_running = []

    def job_is_complete():
        slices = get(k8s_namespace, "endpointslices -l kubernetes.io/service-name=stand-in")["items"]
        endpoints = [endpoint for item in slices for endpoint in item.get("endpoints") or []]
        assert not [e for e in endpoints if e["conditions"].get("ready")], json.dumps(endpoints)

        for pod in get(k8s_namespace, "pods -l app=stand-in")["items"]:
            conditions = {c["type"]: c for c in pod["status"].get("conditions", [])}
            if conditions.get("ContainersReady", {}).get("status") == "True":
                seen_while_running.append(conditions["Ready"]["status"])

        job = json.loads(kubectl(f"get job/stand-in -n {k8s_namespace} --ignore-not-found -o json") or "{}")
        conditions = job.get("status", {}).get("conditions", [])
        return any(c["type"] == "Complete" and c["status"] == "True" for c in conditions)

    wait_until(job_is_complete, "the probe Job to complete")
    assert seen_while_running, "the probe finished before it could be observed"
    assert set(seen_while_running) == {"False"}
    wait_for_reason(k8s_namespace, "stand-in", "ProbeComplete")

    kubectl("delete --timeout=30s -f -", [service, assertion])
