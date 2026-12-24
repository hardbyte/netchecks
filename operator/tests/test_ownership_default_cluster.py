from .helpers import get, kubectl, network_assertion, tcp_rule, wait_for_reason, wait_until

GENERATION = "netchecks.io/spec-generation"
JOB_SPEC = {
    "template": {
        "spec": {
            "restartPolicy": "Never",
            # Never scheduled, so the image doesn't have to exist
            "nodeSelector": {"netchecks.io/no-such-node": "true"},
            "containers": [{"name": "backup", "image": "backup"}],
        }
    }
}


def test_unrelated_objects_with_the_same_name_are_not_touched(netchecks, k8s_namespace):
    metadata = {"namespace": k8s_namespace}
    foreign = {
        "cronjob/nightly-backup": {
            "apiVersion": "batch/v1",
            "kind": "CronJob",
            "metadata": {**metadata, "name": "nightly-backup"},
            "spec": {"schedule": "0 0 1 1 *", "jobTemplate": {"spec": JOB_SPEC}},
        },
        "job/migration": {
            "apiVersion": "batch/v1",
            "kind": "Job",
            "metadata": {**metadata, "name": "migration"},
            "spec": JOB_SPEC,
        },
        "configmap/settings": {
            "apiVersion": "v1",
            "kind": "ConfigMap",
            "metadata": {**metadata, "name": "settings"},
            "data": {"config.json": "{}"},
        },
    }
    kubectl("apply -f -", list(foreign.values()))
    before = {name: get(k8s_namespace, name) for name in foreign}

    assertions = [
        network_assertion(k8s_namespace, name, [tcp_rule()]) for name in ("nightly-backup", "migration", "settings")
    ]
    kubectl("apply -f -", assertions)

    # A one-time assertion doesn't need the CronJob's name, so it runs and leaves the CronJob alone
    wait_for_reason(k8s_namespace, "nightly-backup", "ProbeComplete")
    for name, kind in (("migration", "Job"), ("settings", "ConfigMap")):
        status = wait_for_reason(k8s_namespace, name, "NameConflict")
        assert f'{kind} named "{name}" already exists' in status["conditions"][0]["message"]

    for name, original in before.items():
        current = get(k8s_namespace, name)
        assert current["metadata"]["uid"] == original["metadata"]["uid"]
        assert "ownerReferences" not in current["metadata"]
        assert current.get("spec", {}).get("schedule") == original.get("spec", {}).get("schedule")
        assert current.get("data") == original.get("data")

    # Nothing else was created for the conflicting assertions
    assert kubectl(f"get configmap/migration job/settings -n {k8s_namespace} --ignore-not-found") == ""

    kubectl("delete --timeout=30s -f -", [*assertions, *foreign.values()])


def test_report_of_an_edited_assertion_is_tied_to_its_spec(netchecks, k8s_namespace):
    name = "edited-schedule"

    def apply(rule_name):
        # Runs are started by hand below. The labels imitate those of a Helm chart.
        labels = {"app.kubernetes.io/name": "my-app", "app.kubernetes.io/instance": "my-release"}
        kubectl(
            "apply -f -",
            network_assertion(
                k8s_namespace,
                name,
                [tcp_rule(rule_name)],
                schedule="0 0 1 1 *",
                template={"metadata": {"labels": labels}},
            ),
        )

    def run(suffix):
        kubectl(f"create job {name}-{suffix} -n {k8s_namespace} --from=cronjob/{name}")

    def report():
        return get(k8s_namespace, f"policyreport/{name}")

    apply("first")
    wait_for_reason(k8s_namespace, name, "Progressing")
    run("one")
    wait_for_reason(k8s_namespace, name, "ProbeComplete")
    generation = report()["metadata"]["annotations"][GENERATION]
    assert generation == str(get(k8s_namespace, f"networkassertion/{name}")["metadata"]["generation"])

    pods = get(k8s_namespace, f"pods -l netchecks.io/assertion={name}")["items"]
    assert [pod["metadata"]["labels"]["app.kubernetes.io/name"] for pod in pods] == ["my-app"]

    apply("second")
    status = wait_for_reason(k8s_namespace, name, "Progressing")
    assert "summary" not in status
    assert report()["metadata"]["annotations"][GENERATION] == generation
    assert report()["results"][0]["policy"] == "first"

    run("two")
    wait_for_reason(k8s_namespace, name, "ProbeComplete")
    assert report()["metadata"]["annotations"][GENERATION] == str(int(generation) + 1)
    assert [result["policy"] for result in report()["results"]] == ["second"]

    kubectl(f"delete networkassertion/{name} -n {k8s_namespace} --timeout=30s")
    wait_until(
        lambda: kubectl(f"get cronjob/{name} -n {k8s_namespace} --ignore-not-found") == "", "the CronJob to be deleted"
    )
