import time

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

    pod_template = get(k8s_namespace, f"job/{name}-one")["spec"]["template"]
    assert pod_template["metadata"]["labels"]["app.kubernetes.io/name"] == "my-app"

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


def test_updates_only_change_what_the_operator_sets(netchecks, k8s_namespace):
    name = "tuned"

    def apply(**template_spec):
        template = {"spec": template_spec}
        kubectl(
            "apply -f -",
            network_assertion(k8s_namespace, name, [tcp_rule()], schedule="0 0 1 1 *", template=template),
        )
        return wait_for_reason(k8s_namespace, name, "Progressing")

    def cron_job():
        return get(k8s_namespace, f"cronjob/{name}")

    def pod_spec():
        return cron_job()["spec"]["jobTemplate"]["spec"]["template"]["spec"]

    apply(nodeSelector={"kubernetes.io/os": "linux"}, serviceAccountName="default")
    assert pod_spec()["nodeSelector"] == {"kubernetes.io/os": "linux"}
    assert cron_job()["spec"]["concurrencyPolicy"] == "Forbid"

    # Someone suspends the CronJob and adds an annotation
    kubectl(f'patch cronjob/{name} -n {k8s_namespace} -p \'{{"spec": {{"suspend": true}}}}\'')
    kubectl(f"annotate cronjob/{name} -n {k8s_namespace} example.com/note=kept")

    # A setting that is removed from the assertion is removed from the CronJob
    apply(serviceAccountName="default")
    assert "nodeSelector" not in pod_spec()
    assert cron_job()["spec"]["suspend"] is True
    assert cron_job()["metadata"]["annotations"]["example.com/note"] == "kept"

    # Reconciling again changes nothing
    kubectl(f"create job {name}-run -n {k8s_namespace} --from=cronjob/{name}")
    wait_for_reason(k8s_namespace, name, "ProbeComplete")
    time.sleep(3)
    kinds = ("cronjob", "configmap", "policyreport")
    versions = [get(k8s_namespace, f"{kind}/{name}")["metadata"]["resourceVersion"] for kind in kinds]
    for i in range(3):
        kubectl(f"annotate networkassertion/{name} -n {k8s_namespace} --overwrite reconcile-at={i}")
        time.sleep(1)
    assert versions == [get(k8s_namespace, f"{kind}/{name}")["metadata"]["resourceVersion"] for kind in kinds]

    kubectl(f"delete networkassertion/{name} -n {k8s_namespace} --timeout=30s")


def test_edit_that_kubernetes_rejects_replaces_the_old_pass(netchecks, k8s_namespace):
    def assertion(name, **spec):
        return network_assertion(k8s_namespace, name, [tcp_rule()], **spec)

    kubectl("apply -f -", [assertion("bad-schedule", schedule="* * * * *"), assertion("bad-label")])
    for name in ("bad-schedule", "bad-label"):
        wait_for_reason(k8s_namespace, name, "ProbeComplete", timeout=120)

    template = {"metadata": {"labels": {"app": "not valid"}}}
    edited = [assertion("bad-schedule", schedule="not a cron"), assertion("bad-label", template=template)]
    kubectl("apply -f -", edited)
    for name in ("bad-schedule", "bad-label"):
        wait_for_reason(k8s_namespace, name, "ProbeRejected")
        report = get(k8s_namespace, f"policyreport/{name}")
        assert [entry["result"] for entry in report["results"]] == ["error"]
        assert report["metadata"]["annotations"][GENERATION] == "2"

    # Correcting the assertion gives it results again
    kubectl("apply -f -", assertion("bad-label"))
    wait_for_reason(k8s_namespace, "bad-label", "ProbeComplete")
    kubectl("delete --timeout=30s -f -", edited)


def test_edit_that_a_quota_refuses_replaces_the_old_pass(netchecks, k8s_namespace):
    def assertion(port):
        return network_assertion(k8s_namespace, "refused", [tcp_rule(port=port)])

    kubectl("apply -f -", assertion(443))
    wait_for_reason(k8s_namespace, "refused", "ProbeComplete")

    quota = {
        "apiVersion": "v1",
        "kind": "ResourceQuota",
        "metadata": {"name": "no-jobs", "namespace": k8s_namespace},
        "spec": {"hard": {"count/jobs.batch": "0"}},
    }
    kubectl("apply -f -", quota)
    wait_until(lambda: get(k8s_namespace, "resourcequota/no-jobs").get("status", {}).get("hard"), "the quota to apply")

    kubectl("apply -f -", assertion(444))
    wait_for_reason(k8s_namespace, "refused", "ProbeRejected")
    report = get(k8s_namespace, "policyreport/refused")
    assert [entry["result"] for entry in report["results"]] == ["error"]
    assert "exceeded quota" in report["results"][0]["message"]

    # The probe runs once it is allowed to, without another edit
    kubectl("delete -f -", quota)
    wait_for_reason(k8s_namespace, "refused", "ProbeComplete", timeout=120)
    kubectl("delete --timeout=30s -f -", assertion(444))
