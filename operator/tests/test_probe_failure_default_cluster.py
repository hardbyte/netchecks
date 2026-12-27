import json
import subprocess
import time


def kubectl(command):
    return subprocess.run(f"kubectl {command}", shell=True, check=True, capture_output=True).stdout


def wait_for_reason(namespace, reason, timeout=60):
    """Wait until the assertion's status condition has the given reason, then return the status."""
    deadline = time.monotonic() + timeout
    status = {}
    while time.monotonic() < deadline:
        assertion = json.loads(kubectl(f"get networkassertion/crashing-probe -n {namespace} -o json"))
        status = assertion.get("status", {})
        current = status.get("observedGeneration") == assertion["metadata"]["generation"]
        if current and status["conditions"][0]["reason"] == reason:
            return status
        time.sleep(1)
    raise AssertionError(f"assertion did not reach {reason}, last status: {status}")


def get_report(namespace):
    return json.loads(kubectl(f"get policyreport/crashing-probe -n {namespace} -o json"))


def test_crashed_probe_replaces_earlier_pass(netchecks, k8s_namespace, test_file_path):
    valid_manifest = test_file_path("crashing-probe-fixed.yaml")
    crashing_manifest = test_file_path("crashing-probe.yaml")

    kubectl(f"apply -n {k8s_namespace} -f {valid_manifest}")
    status = wait_for_reason(k8s_namespace, "ProbeComplete")
    assert status["summary"] == {"pass": 1}
    assert get_report(k8s_namespace)["summary"] == {"pass": 1}
    [passed] = status["checks"]
    assert passed["name"] == "k8s-api"
    assert passed["result"] == "pass"
    assert passed["lastRunTime"] == passed["lastSuccessTime"]

    # While the Job is being retried the status explains what went wrong
    kubectl(f"apply -n {k8s_namespace} -f {crashing_manifest}")
    for _ in range(60):
        status = wait_for_reason(k8s_namespace, "Progressing")
        message = status["conditions"][0]["message"]
        if "exit code 1" in message:
            break
        time.sleep(1)
    assert "exit code 1" in message
    assert "summary" not in status
    # The new spec has no result yet, but the times of earlier runs still hold
    assert status["checks"] == [{**passed, "result": "unknown"}]

    # Give up on the next failure instead of waiting minutes for every retry
    kubectl(f"""patch job/crashing-probe -n {k8s_namespace} --type merge -p '{{"spec": {{"backoffLimit": 0}}}}'""")

    status = wait_for_reason(k8s_namespace, "ProbeFailed")
    assert status["conditions"][0]["status"] == "False"
    assert status["summary"] == {"error": 1}
    [crashed] = status["checks"]
    assert crashed["result"] == "error"
    assert crashed["lastRunTime"] > passed["lastRunTime"]
    assert crashed["lastSuccessTime"] == passed["lastSuccessTime"]

    report = get_report(k8s_namespace)
    assert report["summary"] == {"error": 1}
    assert len(report["results"]) == 1
    assert report["results"][0]["policy"] == "k8s-api"
    assert report["results"][0]["result"] == "error"
    assert "exit code 1" in report["results"][0]["message"]

    # A later successful run clears the error
    kubectl(f"apply -n {k8s_namespace} -f {valid_manifest}")
    status = wait_for_reason(k8s_namespace, "ProbeComplete")
    assert status["summary"] == {"pass": 1}
    assert get_report(k8s_namespace)["summary"] == {"pass": 1}

    kubectl(f"delete -n {k8s_namespace} -f {valid_manifest} --timeout=30s")
