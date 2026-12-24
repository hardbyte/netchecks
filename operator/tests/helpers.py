import json
import subprocess
import time


def kubectl(command, manifest=None):
    """Run kubectl, with an optional manifest (one object or a list of them) on stdin."""
    if manifest is not None:
        items = manifest if isinstance(manifest, list) else [manifest]
        manifest = json.dumps({"apiVersion": "v1", "kind": "List", "items": items})
    result = subprocess.run(
        f"kubectl {command}", shell=True, capture_output=True, text=True, input=manifest, check=False
    )
    assert result.returncode == 0, f"kubectl {command} failed: {result.stderr}"
    return result.stdout


def get(namespace, resource):
    return json.loads(kubectl(f"get {resource} -n {namespace} -o json"))


def wait_until(check, description, timeout=90):
    """Poll until check() returns something truthy, and return it."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        result = check()
        if result:
            return result
        time.sleep(1)
    raise AssertionError(f"timed out waiting for {description}")


def wait_for_reason(namespace, name, reason, timeout=90):
    """Wait until the assertion's status condition has the given reason, then return the status."""
    status = {}

    def current_status():
        nonlocal status
        assertion = get(namespace, f"networkassertion/{name}")
        status = assertion.get("status", {})
        conditions = status.get("conditions") or [{}]
        # Errors don't update observedGeneration
        is_current = (
            conditions[0].get("status") == "False"
            or status.get("observedGeneration") == assertion["metadata"]["generation"]
        )
        return is_current and conditions[0].get("reason") == reason and status

    try:
        return wait_until(current_status, reason, timeout)
    except AssertionError:
        raise AssertionError(f"{name} did not reach {reason}, last status: {status}") from None


def network_assertion(namespace, name, rules, annotations=None, **spec):
    return {
        "apiVersion": "netchecks.io/v1",
        "kind": "NetworkAssertion",
        "metadata": {"name": name, "namespace": namespace, "annotations": annotations or {}},
        "spec": {"rules": rules, **spec},
    }


def tcp_rule(name="k8s-api", host="kubernetes.default.svc", port=443, expected="pass", **fields):
    return {"name": name, "type": "tcp", "host": host, "port": port, "expected": expected, **fields}
