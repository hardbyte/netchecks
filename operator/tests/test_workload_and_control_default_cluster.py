import json
import os
import time

import pytest

from .conftest import IMAGE_TAG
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
    assert (
        kubectl(f"get job/like-storefront cronjob/like-storefront-scheduled -n {k8s_namespace} --ignore-not-found")
        == ""
    )

    workload = deployment(k8s_namespace, dnsConfig={"options": [{"name": "ndots", "value": "2"}]})
    kubectl("apply -f -", workload)
    reconcile_now(k8s_namespace, "like-storefront", "like-storefront-scheduled")
    wait_for_reason(k8s_namespace, "like-storefront", "ProbeComplete")
    wait_for_reason(k8s_namespace, "like-storefront-scheduled", "Progressing")
    kubectl(f"create job manual-run -n {k8s_namespace} --from=cronjob/like-storefront-scheduled")
    wait_for_reason(k8s_namespace, "like-storefront-scheduled", "ProbeComplete")

    dns_config = {"options": [{"name": "ndots", "value": "2"}]}
    for name in ("like-storefront", "like-storefront-scheduled"):
        [pod] = get(k8s_namespace, f"pods -l netchecks.io/assertion={name}")["items"]
        assert pod["metadata"]["annotations"]["example.com/team"] == "shop"
        assert pod["spec"]["dnsConfig"] == dns_config
        [result] = get(k8s_namespace, f"policyreport/{name}")["results"]
        assert result["result"] == "pass"
        assert json.loads(result["properties"]["nameResolution"]) == {"dnsConfig": dns_config}

    # Without the workload, the scheduled probe can't run anymore. The other one already has.
    kubectl("delete --timeout=30s -f -", workload)
    reconcile_now(k8s_namespace, "like-storefront", "like-storefront-scheduled")
    status = wait_for_reason(k8s_namespace, "like-storefront-scheduled", "WorkloadNotFound")
    assert "summary" not in status
    report = get(k8s_namespace, "policyreport/like-storefront-scheduled")
    assert report["summary"] == {"error": 1}
    assert "does not exist" in report["results"][0]["message"]
    assert get(k8s_namespace, "policyreport/like-storefront")["summary"] == {"pass": 1}

    kubectl("delete --timeout=30s -f -", [one_time, scheduled])


def test_finished_probes_do_not_affect_the_workload(netchecks, k8s_namespace):
    workload = deployment(k8s_namespace)
    workload["spec"]["replicas"] = 2
    workload["spec"]["template"]["spec"]["containers"] = [
        {"name": "main", "image": f"ghcr.io/hardbyte/netchecks:{IMAGE_TAG}", "command": ["sleep", "3600"]}
    ]
    budget = {
        "apiVersion": "policy/v1",
        "kind": "PodDisruptionBudget",
        "metadata": {"name": "storefront", "namespace": k8s_namespace},
        "spec": {"maxUnavailable": 1, "selector": {"matchLabels": LABELS}},
    }

    def disruptions_allowed():
        return get(k8s_namespace, "pdb/storefront")["status"].get("disruptionsAllowed")

    kubectl("apply -f -", [workload, budget])
    wait_until(lambda: disruptions_allowed() == 1, "the workload to be available")

    # One probe reports a result, and the other one crashes until its Job gives up
    crashing = {"name": "crash", "type": "http", "url": "https://kubernetes.default.svc", "body": "unsupported"}
    assertions = [
        network_assertion(k8s_namespace, "finished", [tcp_rule()], workloadRef=REF),
        network_assertion(k8s_namespace, "crashed", [crashing], workloadRef=REF),
    ]
    kubectl("apply -f -", assertions)
    wait_until(lambda: disruptions_allowed() == 0, "the probes to interfere with the budget while they run")
    wait_for_reason(k8s_namespace, "finished", "ProbeComplete")
    wait_for_reason(k8s_namespace, "crashed", "ProbeFailed", timeout=300)

    def finished_pods():
        pods = get(k8s_namespace, "pods -l netchecks.io/assertion")["items"]
        return [pod for pod in pods if pod["metadata"]["labels"]["netchecks.io/assertion"] in ("finished", "crashed")]

    def labels_are_reset():
        names = {pod["metadata"]["labels"]["app.kubernetes.io/name"] for pod in finished_pods()}
        return names == {"netchecks"}

    wait_until(labels_are_reset, "the labels to be reset")
    assert len(finished_pods()) > 2, "the crashed probe should have been retried"
    wait_until(lambda: disruptions_allowed() == 1, "the budget to allow disruptions again")

    kubectl("delete --timeout=60s -f -", [*assertions, budget, workload])


def test_results_survive_when_a_daemon_set_deletes_the_probe_pod(netchecks, k8s_namespace):
    labels = {"app": "node-agent"}
    container = {"name": "main", "image": f"ghcr.io/hardbyte/netchecks:{IMAGE_TAG}", "command": ["sleep", "3600"]}
    agent = {
        "apiVersion": "apps/v1",
        "kind": "DaemonSet",
        "metadata": {"name": "node-agent", "namespace": k8s_namespace},
        "spec": {
            "selector": {"matchLabels": labels},
            "template": {"metadata": {"labels": labels}, "spec": {"containers": [container]}},
        },
    }
    kubectl("apply -f -", agent)
    ref = {"kind": "DaemonSet", "name": "node-agent"}
    template = {"metadata": {"labels": labels}}
    names = ("like-agent", "copied-from-agent")
    assertions = [
        network_assertion(k8s_namespace, names[0], [tcp_rule()], workloadRef=ref),
        network_assertion(k8s_namespace, names[1], [tcp_rule()], template=template),
    ]
    kubectl("apply -f -", assertions)
    for name in names:
        wait_for_reason(k8s_namespace, name, "ProbeComplete")

    def probe_pods():
        pods = get(k8s_namespace, "pods -l netchecks.io/assertion")["items"]
        return {pod["metadata"]["labels"]["netchecks.io/assertion"]: pod for pod in pods}

    # Its controller would adopt a finished pod that has the labels but no controller, and delete it
    wait_until(lambda: "app" not in probe_pods()["like-agent"]["metadata"]["labels"], "the labels to be reset")
    time.sleep(5)
    [owner] = probe_pods()["like-agent"]["metadata"]["ownerReferences"]
    assert (owner["kind"], owner["controller"]) == ("Job", True)

    # That does happen if the labels are copied by hand. The results stay, whoever deletes the pod.
    kubectl(f"delete pods -l netchecks.io/assertion=copied-from-agent -n {k8s_namespace}")
    before = get(k8s_namespace, "policyreport/copied-from-agent")
    reconcile_now(k8s_namespace, *names)
    time.sleep(5)
    for name in names:
        assert wait_for_reason(k8s_namespace, name, "ProbeComplete")["summary"] == {"pass": 1}
    after = get(k8s_namespace, "policyreport/copied-from-agent")
    assert after["metadata"]["resourceVersion"] == before["metadata"]["resourceVersion"]

    kubectl("delete --timeout=60s -f -", [*assertions, agent])


def test_unfinished_run_of_an_older_version_gets_a_deadline(netchecks, k8s_namespace):
    name = "upgraded"
    kubectl("apply -f -", network_assertion(k8s_namespace, name, [tcp_rule()], schedule="0 0 1 1 *"))
    wait_for_reason(k8s_namespace, name, "Progressing")
    cron_job = get(k8s_namespace, f"cronjob/{name}")

    # Older versions set no deadline, and the labels of the Job came from the assertion's template
    pod_spec = {
        "restartPolicy": "Never",
        "containers": [{"name": "netcheck", "image": "netcheck"}],
        "nodeSelector": {"netchecks.io/no-such-node": "true"},
    }
    owner = {"apiVersion": "batch/v1", "kind": "CronJob", "name": name, "uid": cron_job["metadata"]["uid"]}
    metadata = {"name": f"{name}-1", "namespace": k8s_namespace, "labels": {"app": "shop"}}
    job = {"apiVersion": "batch/v1", "kind": "Job", "spec": {"template": {"spec": pod_spec}}}
    kubectl("apply -f -", {**job, "metadata": {**metadata, "ownerReferences": [{**owner, "controller": True}]}})
    active = {"apiVersion": "batch/v1", "kind": "Job", "name": f"{name}-1", "namespace": k8s_namespace}
    status = json.dumps({"status": {"active": [active]}})
    kubectl(f"patch cronjob/{name} -n {k8s_namespace} --subresource=status --type=merge -p '{status}'")

    def deadline():
        return get(k8s_namespace, f"job/{name}-1")["spec"].get("activeDeadlineSeconds")

    wait_until(lambda: deadline() == 900, "the Job to get a deadline")

    kubectl(f"delete networkassertion/{name} -n {k8s_namespace} --timeout=30s")


def test_scheduled_probe_that_cannot_start_ends_as_an_error(netchecks, k8s_namespace):
    name = "stuck"
    settings = {
        "apiVersion": "v1",
        "kind": "ConfigMap",
        "metadata": {"name": "stuck-settings", "namespace": k8s_namespace},
        "data": {"key": "value"},
    }
    context = [{"name": "settings", "configMap": {"name": "stuck-settings"}}]
    assertion = network_assertion(k8s_namespace, name, [tcp_rule()], schedule="0 0 1 1 *", context=context)
    kubectl("apply -f -", [settings, assertion])
    wait_for_reason(k8s_namespace, name, "Progressing")
    kubectl(f"create job {name}-one -n {k8s_namespace} --from=cronjob/{name}")
    [passed] = wait_for_reason(k8s_namespace, name, "ProbeComplete")["checks"]
    assert passed["result"] == "pass"

    # The pod can't start without the ConfigMap that it mounts
    kubectl("delete -f -", settings)
    kubectl(f"create job {name}-two -n {k8s_namespace} --from=cronjob/{name}")
    job = get(k8s_namespace, f"job/{name}-two")
    assert job["spec"]["activeDeadlineSeconds"] == 900
    kubectl(f'patch job/{name}-two -n {k8s_namespace} -p \'{{"spec": {{"activeDeadlineSeconds": 5}}}}\'')
    status = wait_for_reason(k8s_namespace, name, "ProbeFailed")
    assert status["summary"] == {"error": 1}
    assert "didn't finish in time" in status["conditions"][0]["message"]
    # Nothing shows that the check ran, so its times don't change
    assert status["checks"] == [{**passed, "result": "error"}]
    assert get(k8s_namespace, f"policyreport/{name}")["summary"] == {"error": 1}

    kubectl("delete --timeout=30s -f -", assertion)


def test_control_fails_when_the_destination_is_down(netchecks, k8s_namespace):
    # Nothing listens on this port, so the check is blocked and its control fails.
    down = {"host": "kubernetes.default.svc", "port": 9999, "timeout": 3}
    control = {"assertion": "control-down", "rule": "reachable"}
    blocked = tcp_rule("blocked", expected="fail", control=control, **down)
    assertions = [
        network_assertion(k8s_namespace, "destination-down", [blocked]),
        # The probe reports this rule under another name than the one in the spec
        network_assertion(k8s_namespace, "templated-name", [{**blocked, "name": "{{ 'block' + 'ed' }}"}]),
        network_assertion(k8s_namespace, "control-down", [tcp_rule("reachable", **down)]),
    ]
    kubectl("apply -f -", assertions)
    wait_for_reason(k8s_namespace, "control-down", "ProbeComplete")
    for name in ("destination-down", "templated-name"):
        status = wait_for_reason(k8s_namespace, name, "ProbeComplete")
        assert status["summary"] == {"error": 1}
        assert report_result(k8s_namespace, name, "blocked")["result"] == "error"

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
