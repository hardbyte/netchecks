//! Taking the workload's labels off probe pods that have finished.
//!
//! A probe has the labels of the workload it stands in for, so everything that
//! selects the workload's pods selects the probe as well. That is needed for
//! network policies while it runs. Afterwards the pod stays around with its Job,
//! where it would stop a PodDisruptionBudget from allowing evictions, and a
//! HorizontalPodAutoscaler from scaling, until the Job is deleted.

use std::collections::BTreeMap;

use k8s_openapi::api::batch::v1::{CronJob, Job};
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;
use kube::api::{Api, ListParams, Patch, PatchParams};
use kube::{Client, ResourceExt};
use serde_json::json;

use crate::crd::NetworkAssertion;
use crate::ownership::{is_controlled_by, pods_of_job};
use crate::reconciler::{is_finished, list_probe_jobs, probe_labels, ReconcileError};

/// Give the finished pods of an assertion the labels of a plain probe pod.
///
/// This waits for the whole Job, since its controller would undo the change of the
/// owner reference while the Job is being retried.
pub async fn reset_labels_of_finished_pods(
    client: &Client,
    na: &NetworkAssertion,
) -> Result<(), ReconcileError> {
    let (Some(namespace), Some(uid)) = (na.namespace(), na.uid()) else {
        return Ok(());
    };
    let name = na.name_any();
    let cron_jobs: Api<CronJob> = Api::namespaced(client.clone(), &namespace);
    let cron_job = cron_jobs
        .get_opt(&name)
        .await?
        .filter(|cron_job| is_controlled_by(&cron_job.metadata, &uid));
    let mut owners = vec![uid];
    owners.extend(cron_job.and_then(|cron_job| cron_job.uid()));

    let mut jobs = list_probe_jobs(client, &name, &namespace, &owners).await?;
    jobs.retain(is_finished);
    if jobs.is_empty() {
        return Ok(());
    }
    let job_names: Vec<_> = jobs.iter().map(|job| job.name_any()).collect();
    let selector = format!("job-name in ({})", job_names.join(","));
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), &namespace);
    let pods = pods_api
        .list(&ListParams::default().labels(&selector))
        .await?
        .items;

    for job in &jobs {
        for pod in pods_of_job(pods.clone(), job) {
            let Some(labels) = label_changes(&pod, job, &name) else {
                continue;
            };
            // These have to be separate changes. A budget is only calculated again
            // after a change to a pod that it selects, so removing the labels
            // doesn't do it. A pod without a controller doesn't count, so the first
            // change does. The Job still owns the pod and deletes it.
            patch(
                &pods_api,
                &pod,
                json!({"ownerReferences": without_controller(&pod)}),
            )
            .await?;
            patch(&pods_api, &pod, json!({"labels": labels})).await?;
            tracing::debug!(pod = %pod.name_any(), "reset the labels of a finished probe pod");
        }
    }
    Ok(())
}

async fn patch(
    pods: &Api<Pod>,
    pod: &Pod,
    mut metadata: serde_json::Value,
) -> Result<(), kube::Error> {
    // This makes the patch fail if the name now belongs to another pod.
    metadata["uid"] = json!(pod.uid());
    let patch = Patch::Merge(json!({"metadata": metadata}));
    match pods
        .patch_metadata(&pod.name_any(), &PatchParams::default(), &patch)
        .await
    {
        Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
        result => result.map(|_| ()),
    }
}

fn without_controller(pod: &Pod) -> Vec<OwnerReference> {
    let mut owners = pod.owner_references().to_vec();
    for owner in &mut owners {
        owner.controller = None;
    }
    owners
}

/// The label values to patch, with `None` for labels to remove, or `None` if the
/// pod is still running or has nothing to change.
///
/// Only labels from the Job's template are removed. Others were added by
/// Kubernetes, which needs them, or by something else in the cluster.
fn label_changes(pod: &Pod, job: &Job, name: &str) -> Option<BTreeMap<String, Option<String>>> {
    let phase = pod.status.as_ref()?.phase.as_deref()?;
    if !matches!(phase, "Succeeded" | "Failed") {
        return None;
    }
    let own_labels = probe_labels(name);
    let template_labels = job.spec.as_ref()?.template.metadata.as_ref()?.labels.iter();
    let mut changes: BTreeMap<_, _> = template_labels
        .flatten()
        .filter(|(key, _)| !is_job_label(key))
        .map(|(key, _)| (key.clone(), own_labels.get(key).cloned()))
        .collect();
    changes.retain(|key, value| pod.labels().get(key) != value.as_ref());
    Some(changes).filter(|changes| !changes.is_empty())
}

/// Whether Kubernetes uses the label to tell the pods of a Job apart.
pub fn is_job_label(key: &str) -> bool {
    key == "controller-uid" || key == "job-name" || key.starts_with("batch.kubernetes.io/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pod(phase: &str, labels: serde_json::Value) -> Pod {
        serde_json::from_value(json!({
            "metadata": {"labels": labels},
            "status": {"phase": phase},
        }))
        .unwrap()
    }

    fn job(labels: serde_json::Value) -> Job {
        serde_json::from_value(json!({"spec": {"template": {"metadata": {"labels": labels}}}}))
            .unwrap()
    }

    #[test]
    fn finished_pods_lose_the_labels_of_their_workload() {
        let template = json!({
            "app": "shop",
            "app.kubernetes.io/name": "storefront",
            "app.kubernetes.io/instance": "probe",
            "netchecks.io/assertion": "probe",
            // The API server adds these to the template of a Job
            "job-name": "probe",
            "batch.kubernetes.io/controller-uid": "1",
        });
        let mut labels = template.clone();
        labels["added-by-something-else"] = json!("yes");

        for phase in ["Succeeded", "Failed"] {
            let changes =
                label_changes(&pod(phase, labels.clone()), &job(template.clone()), "probe");
            assert_eq!(
                json!(changes),
                json!({"app": null, "app.kubernetes.io/name": "netchecks"})
            );
        }
        for phase in ["Running", "Pending", "Unknown"] {
            let changes =
                label_changes(&pod(phase, labels.clone()), &job(template.clone()), "probe");
            assert_eq!(changes, None);
        }

        labels["app.kubernetes.io/name"] = json!("netchecks");
        labels.as_object_mut().unwrap().remove("app");
        assert_eq!(
            label_changes(&pod("Succeeded", labels), &job(template), "probe"),
            None
        );
    }
}
