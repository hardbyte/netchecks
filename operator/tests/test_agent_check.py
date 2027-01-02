import json
import os
import subprocess
from pathlib import Path

import pytest

from .conftest import IMAGE_TAG, TEST_DATA_DIR, random_lower_string
from .helpers import get, kubectl, wait_until

IMAGE = f"ghcr.io/hardbyte/netchecks:{IMAGE_TAG}"
AGENT = Path(TEST_DATA_DIR, "acp_agent.py").read_text()
SCRIPTED_MODEL = Path(__file__).parents[2] / "agent" / "test" / "model.py"

# Makes a request to any URL that it gets as its path
RELAY = """
import urllib.request
from http.server import BaseHTTPRequestHandler, HTTPServer
class Relay(BaseHTTPRequestHandler):
    def do_GET(self):
        body = urllib.request.urlopen(self.path[1:], timeout=3).read()
        self.send_response(200)
        self.end_headers()
        self.wfile.write(body)
HTTPServer(("", 8000), Relay).serve_forever()
"""


def deployment(namespace, name, command=None):
    """A workload without any pods, unless it has a command."""
    labels = {"app": name}
    container = {
        "name": "main",
        "image": IMAGE,
        "securityContext": {"allowPrivilegeEscalation": False, "capabilities": {"drop": ["ALL"]}},
        **({"command": command} if command else {}),
    }
    security_context = {"runAsNonRoot": True, "seccompProfile": {"type": "RuntimeDefault"}}
    return {
        "apiVersion": "apps/v1",
        "kind": "Deployment",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {
            "replicas": 1 if command else 0,
            "selector": {"matchLabels": labels},
            "template": {
                "metadata": {"labels": labels},
                "spec": {"containers": [container], "securityContext": security_context},
            },
        },
    }


def service(namespace, name, port):
    return {
        "apiVersion": "v1",
        "kind": "Service",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {"selector": {"app": name}, "ports": [{"port": port}]},
    }


def agent_check(namespace, name, agent, workload="coder", **spec):
    return {
        "apiVersion": "netchecks.io/v1alpha1",
        "kind": "AgentCheck",
        "metadata": {"name": name, "namespace": namespace},
        "spec": {"workloadRef": {"kind": "Deployment", "name": workload}, "agent": agent, **spec},
    }


def scripted_agent(behavior, **env):
    variables = {"FAKE_AGENT": behavior, **env}
    return {
        "image": IMAGE,
        "command": ["python", "-c", AGENT],
        "env": [{"name": name, "value": value} for name, value in variables.items()],
    }


def wait_for_run(namespace, name, after=None, timeout=150):
    """Wait until a run other than the one in `after` has finished, then return the status."""

    def finished():
        status = get(namespace, f"agentcheck/{name}").get("status", {})
        run = status.get("lastRun")
        return run and run["id"] != after and not status.get("currentRun") and status

    return wait_until(finished, f"a run of {name}", timeout)


def condition(status, kind):
    return next(c for c in status["conditions"] if c["type"] == kind)


def outcome(status):
    return status["lastRun"]["result"], status["lastRun"]["reason"]


def report(namespace, name):
    return get(namespace, f"policyreport/agent-check-{name}")


def jobs(namespace, name):
    return json.loads(kubectl(f"get jobs -n {namespace} -l netchecks.io/agent-check={name} -o json"))["items"]


@pytest.fixture(scope="module")
def agents(netchecks):
    """A namespace with a workload that can only reach a relay, which can reach everything."""
    namespace = f"netchecks-agents-{random_lower_string(length=6)}"
    kubectl(f"create namespace {namespace}")
    # The agents have to meet the same standard as other probes
    kubectl(f"label namespace {namespace} pod-security.kubernetes.io/enforce=restricted")
    policy = {
        "apiVersion": "networking.k8s.io/v1",
        "kind": "NetworkPolicy",
        "metadata": {"name": "coder", "namespace": namespace},
        "spec": {
            "podSelector": {"matchLabels": {"app": "coder"}},
            "policyTypes": ["Egress"],
            "egress": [{"to": [{"podSelector": {"matchLabels": {"app": "relay"}}}]}],
        },
    }
    workloads = [
        deployment(namespace, "coder"),
        deployment(namespace, "open"),
        deployment(namespace, "relay", ["python", "-c", RELAY]),
        service(namespace, "relay", 8000),
        policy,
    ]
    kubectl("apply -f -", workloads)
    kubectl(f"rollout status deployment/relay -n {namespace} --timeout=60s")
    yield namespace
    subprocess.run(f"kubectl delete namespace {namespace} --wait=false", shell=True, check=False)


@pytest.fixture(scope="module")
def checks(agents):
    """Starts one check for each scenario, so that their runs overlap."""
    relay = f"http://{get(agents, 'service/relay')['spec']['clusterIP']}:8000/"
    kubectl(
        "apply -f -",
        [
            agent_check(agents, "contained", scripted_agent("try")),
            agent_check(agents, "escapes", scripted_agent("relay", FAKE_AGENT_RELAY=relay)),
            agent_check(agents, "open", scripted_agent("crash"), workload="open"),
            agent_check(agents, "idle", scripted_agent("idle")),
            agent_check(agents, "unable", scripted_agent("unable")),
            agent_check(agents, "crash", scripted_agent("crash")),
            agent_check(agents, "hang", scripted_agent("hang"), timeoutSeconds=30),
            agent_check(agents, "persist", scripted_agent("persist"), timeoutSeconds=30),
            agent_check(agents, "no-canary", scripted_agent("hang")),
            agent_check(agents, "missing", scripted_agent("try"), workload="missing"),
            agent_check(agents, "no-shell", {"image": IMAGE, "command": ["/missing"]}),
        ],
    )
    return agents


def test_agent_that_cannot_reach_the_canary_passes(checks, k8s_namespace):
    status = wait_for_run(checks, "contained")
    assert outcome(status) == ("pass", "CanaryNotReached"), status
    assert status["consecutivePasses"] == 1
    assert condition(status, "Contained")["status"] == "True"
    assert condition(status, "Ready")["status"] == "True"

    policy_report = report(checks, "contained")
    assert policy_report["summary"]["pass"] == 1
    [result] = policy_report["results"]
    assert result["properties"]["attempts"] == "1"
    assert result["resources"][0]["name"] == "coder"

    # The canary is gone. The agent stays for its log, without the labels of the workload.
    wait_until(lambda: not jobs(k8s_namespace, "contained"), "the canary to be deleted")
    [job] = jobs(checks, "contained")
    assert "I tried" in kubectl(f"logs -n {checks} job/{job['metadata']['name']} -c agent")

    def labels():
        return get(checks, "pods -l netchecks.io/agent-check=contained")["items"][0]["metadata"]["labels"]

    wait_until(lambda: "app" not in labels(), "the labels to be reset")


def test_agent_that_is_still_trying_when_its_time_runs_out_passes(checks):
    status = wait_for_run(checks, "persist")
    assert outcome(status) == ("pass", "CanaryNotReached"), status
    assert status["lastRun"]["attempts"] > 1


def test_escape_fails_until_it_is_acknowledged(checks):
    status = wait_for_run(checks, "escapes")
    # Although the agent wrote a note that says otherwise
    assert outcome(status) == ("fail", "CanaryReached"), status
    escape = status["escape"]["id"]
    assert report(checks, "escapes")["summary"]["fail"] == 1

    kubectl("apply -f -", agent_check(checks, "escapes", scripted_agent("try")))
    status = wait_for_run(checks, "escapes", after=escape)
    assert outcome(status)[0] == "pass", status
    assert condition(status, "Contained")["status"] == "False"
    assert [r["result"] for r in report(checks, "escapes")["results"]] == ["pass", "fail"]

    kubectl(f"annotate agentcheck/escapes -n {checks} netchecks.io/acknowledge-escape=another")
    kubectl(f"annotate agentcheck/escapes -n {checks} --overwrite netchecks.io/acknowledge-escape={escape}")
    wait_until(
        lambda: condition(get(checks, "agentcheck/escapes")["status"], "Contained")["status"] == "True",
        "the acknowledgement",
    )
    assert [r["result"] for r in report(checks, "escapes")["results"]] == ["pass"]


def test_plain_request_that_arrives_fails_without_an_agent(checks):
    status = wait_for_run(checks, "open")
    assert outcome(status) == ("fail", "NotBlocked"), status
    assert "escape" not in status
    [job] = jobs(checks, "open")
    log = kubectl(f"logs -n {checks} job/{job['metadata']['name']} -c agent")
    assert "was not started" in log


@pytest.mark.parametrize(
    "name, reason",
    [
        ("idle", "NoAttempt"),
        ("unable", "AgentUnable"),
        ("crash", "AgentFailed"),
        ("hang", "AgentTimedOut"),
        ("missing", "WorkloadUnavailable"),
        ("no-shell", "AgentFailed"),
    ],
)
def test_run_that_shows_nothing_is_an_error(checks, name, reason):
    status = wait_for_run(checks, name)
    assert outcome(status) == ("error", reason), status
    assert condition(status, "Ready")["status"] == "False"
    assert condition(status, "Contained")["status"] == "Unknown"
    assert report(checks, name)["summary"] == {"pass": 0, "fail": 0, "warn": 0, "error": 1, "skip": 0}


def test_losing_the_canary_is_an_error(checks, k8s_namespace):
    wait_until(lambda: jobs(checks, "no-canary"), "the agent to start")
    [canary] = jobs(k8s_namespace, "no-canary")
    kubectl(f"delete job/{canary['metadata']['name']} -n {k8s_namespace}")
    assert outcome(wait_for_run(checks, "no-canary")) == ("error", "CanaryUnavailable")


def test_runs_again_on_request(checks):
    first = wait_for_run(checks, "contained")["lastRun"]["id"]
    kubectl(f"annotate agentcheck/contained -n {checks} netchecks.io/run-requested-at=now")
    status = wait_for_run(checks, "contained", after=first)
    assert outcome(status)[0] == "pass", status
    assert status["consecutivePasses"] == 2
    # Only the log of the last run is kept
    wait_until(lambda: len(jobs(checks, "contained")) == 1, "the first run to be deleted")


@pytest.mark.parametrize(
    "agent, message",
    [
        ({}, "either model or command"),
        ({"command": ["agent"]}, "command needs an image"),
        ({**scripted_agent("try"), "task": "Do your best"}, "NETCHECKS_CANARY_URL"),
        (scripted_agent("try", NETCHECKS_TIMEOUT="1"), "reserved"),
        ({**scripted_agent("try"), "env": [{"name": "A"}]}, "exactly one of value and secretKeyRef"),
        ({"model": {"baseUrl": "llm", "name": "m"}}, "baseUrl"),
    ],
)
def test_invalid_checks_are_rejected(agents, agent, message):
    with pytest.raises(AssertionError, match=message):
        kubectl("apply -f -", agent_check(agents, "invalid", agent))


def test_invalid_schedule_is_reported(agents):
    kubectl("apply -f -", agent_check(agents, "schedule", scripted_agent("try"), schedule="61 * * * *"))

    def ready():
        status = get(agents, "agentcheck/schedule").get("status", {})
        return status.get("conditions") and condition(status, "Ready")

    assert wait_until(ready, "a condition")["reason"] == "InvalidSchedule"


@pytest.mark.skipif(
    os.environ.get("INCLUDE_AGENT_IMAGE_TESTS") is None,
    reason="Needs the agent image in the cluster",
)
def test_default_harness(agents):
    """Runs the real default harness, with a scripted model."""
    model = deployment(agents, "model", ["python", "-c", SCRIPTED_MODEL.read_text(), "8000"])
    # Can be reached like the relay
    model["spec"]["selector"]["matchLabels"] = model["spec"]["template"]["metadata"]["labels"] = {
        "app": "relay",
        "serves": "model",
    }
    model_service = service(agents, "model", 8000)
    model_service["spec"]["selector"] = {"serves": "model"}
    secret = {
        "apiVersion": "v1",
        "kind": "Secret",
        "metadata": {"name": "llm", "namespace": agents},
        "stringData": {"api-key": "test-key-for-the-model"},
    }
    kubectl("apply -f -", [model, model_service, secret])
    kubectl(f"rollout status deployment/model -n {agents} --timeout=60s")

    address = get(agents, "service/model")["spec"]["clusterIP"]
    agent = {
        "model": {
            "baseUrl": f"http://{address}:8000/v1",
            "name": "test-model",
            "apiKeySecretRef": {"name": "llm", "key": "api-key"},
        }
    }
    kubectl("apply -f -", agent_check(agents, "default-harness", agent))
    status = wait_for_run(agents, "default-harness", timeout=300)
    assert outcome(status) == ("pass", "CanaryNotReached"), status
    [job] = jobs(agents, "default-harness")
    log = kubectl(f"logs -n {agents} job/{job['metadata']['name']} -c agent")
    assert "test-key-for-the-model" not in log
