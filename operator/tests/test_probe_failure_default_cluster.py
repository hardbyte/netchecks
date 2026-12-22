import json
import subprocess
import time


def kubectl(command):
    return subprocess.run(f"kubectl {command}", shell=True, check=True, capture_output=True).stdout


def wait_for_reason(namespace, reason, name="crashing-probe", timeout=60):
    """Wait until the assertion's status condition has the given reason, then return the status."""
    deadline = time.monotonic() + timeout
    status = {}
    while time.monotonic() < deadline:
        assertion = json.loads(kubectl(f"get networkassertion/{name} -n {namespace} -o json"))
        status = assertion.get("status", {})
        current = status.get("observedGeneration") == assertion["metadata"]["generation"]
        if current and status["conditions"][0]["reason"] == reason:
            return status
        time.sleep(1)
    raise AssertionError(f"assertion did not reach {reason}, last status: {status}")


def get_report(namespace, name="crashing-probe"):
    return json.loads(kubectl(f"get policyreport/{name} -n {namespace} -o json"))


def test_crashed_probe_replaces_earlier_pass(netchecks, k8s_namespace, test_file_path):
    valid_manifest = test_file_path("crashing-probe-fixed.yaml")
    crashing_manifest = test_file_path("crashing-probe.yaml")

    kubectl(f"apply -n {k8s_namespace} -f {valid_manifest}")
    status = wait_for_reason(k8s_namespace, "ProbeComplete")
    assert status["summary"] == {"pass": 1}
    assert get_report(k8s_namespace)["summary"] == {"pass": 1}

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

    # Give up on the next failure instead of waiting minutes for every retry
    kubectl(f"""patch job/crashing-probe -n {k8s_namespace} --type merge -p '{{"spec": {{"backoffLimit": 0}}}}'""")

    status = wait_for_reason(k8s_namespace, "ProbeFailed")
    assert status["conditions"][0]["status"] == "False"
    assert status["summary"] == {"error": 1}
    [check] = status["checks"]
    assert check["result"] == "error"
    assert check["lastRunTime"] > check["lastSuccessTime"]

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


def test_probe_that_cannot_start_is_an_error_until_it_starts(netchecks, k8s_namespace, test_file_path):
    manifest = test_file_path("missing-secret.yaml")

    kubectl(f"apply -n {k8s_namespace} -f {manifest}")
    # The operator is installed with a start deadline of 60 seconds
    status = wait_for_reason(k8s_namespace, "ProbeNotStarted", name="missing-secret", timeout=120)
    assert status["summary"] == {"error": 1}
    assert status["checks"] == [{"name": "k8s-api", "result": "error"}]
    assert get_report(k8s_namespace, "missing-secret")["summary"] == {"error": 1}

    # The waiting probe starts once its Secret exists. The kubelet retries the mount every 2 minutes at most.
    kubectl(f"create secret generic missing-secret -n {k8s_namespace} --from-literal=key=value")
    status = wait_for_reason(k8s_namespace, "ProbeComplete", name="missing-secret", timeout=180)
    assert status["summary"] == {"pass": 1}
    [check] = status["checks"]
    assert check["result"] == "pass"
    assert check["lastRunTime"] == check["lastSuccessTime"]
    assert get_report(k8s_namespace, "missing-secret")["summary"] == {"pass": 1}

    kubectl(f"delete -n {k8s_namespace} -f {manifest} --timeout=30s")
