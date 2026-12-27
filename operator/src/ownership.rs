//! Access to the objects an operator-managed resource owns.
//!
//! The ConfigMap, Job, CronJob and PolicyReport of a NetworkAssertion share its
//! name, so an unrelated object can already be using it. Every write goes
//! through this module, which only touches objects whose controller owner
//! reference carries the assertion's UID.

use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DeleteParams, PostParams, Preconditions};
use kube::{Resource, ResourceExt};
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::reconciler::ReconcileError;

const FIELD_MANAGER: &str = "netchecks-operator";

/// Whether the object's controller is the resource with this UID.
pub fn is_controlled_by(metadata: &ObjectMeta, uid: &str) -> bool {
    metadata
        .owner_references
        .iter()
        .flatten()
        .any(|owner| owner.controller == Some(true) && owner.uid == uid)
}

/// Keep the Jobs controlled by any of the given UIDs.
///
/// Labels alone don't identify a probe Job: anyone who can create Jobs can copy
/// them, and Jobs of a deleted assertion with the same name can linger.
pub fn jobs_controlled_by(jobs: Vec<Job>, uids: &[String]) -> Vec<Job> {
    jobs.into_iter()
        .filter(|job| {
            uids.iter()
                .any(|uid| is_controlled_by(&job.metadata, uid.as_str()))
        })
        .collect()
}

/// Keep the Pods of this Job.
///
/// A finished pod can have the Job as an owner that isn't its controller anymore,
/// see [`crate::finished_pods`].
pub fn pods_of_job(pods: Vec<Pod>, job: &Job) -> Vec<Pod> {
    let uid = job.uid().unwrap_or_default();
    pods.into_iter()
        .filter(|pod| pod.owner_references().iter().any(|owner| owner.uid == uid))
        .collect()
}

/// Fetch an object by name, failing if it belongs to something else.
pub async fn get_owned<K>(
    api: &Api<K>,
    kind: &'static str,
    name: &str,
    owner_uid: &str,
) -> Result<Option<K>, ReconcileError>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
{
    match api.get_opt(name).await? {
        Some(object) if !is_controlled_by(object.meta(), owner_uid) => {
            Err(name_conflict(kind, name))
        }
        object => Ok(object),
    }
}

/// Create the object, failing if the name was taken in the meantime.
pub async fn create_owned<K>(
    api: &Api<K>,
    kind: &'static str,
    desired: &K,
) -> Result<K, ReconcileError>
where
    K: Resource + Clone + DeserializeOwned + Serialize + std::fmt::Debug,
{
    match api.create(&post_params(), desired).await {
        Err(kube::Error::Api(err)) if err.reason == "AlreadyExists" => {
            Err(name_conflict(kind, &desired.name_any()))
        }
        result => Ok(result?),
    }
}

/// How often to retry an update that collides with someone else's.
const UPDATE_ATTEMPTS: usize = 5;

/// Create the object, or update the one that exists.
///
/// The labels and annotations of `desired` are added to an existing object, and
/// `update` changes the rest. Everything it leaves alone keeps its value, such as
/// a CronJob that someone suspended.
pub async fn write_owned<K>(
    api: &Api<K>,
    kind: &'static str,
    owner_uid: &str,
    desired: &K,
    update: impl Fn(&mut K),
) -> Result<K, ReconcileError>
where
    K: Resource + Clone + DeserializeOwned + Serialize + std::fmt::Debug,
{
    let name = desired.name_any();
    let mut attempt = 1;
    loop {
        let Some(mut object) = get_owned(api, kind, &name, owner_uid).await? else {
            return create_owned(api, kind, desired).await;
        };
        object.labels_mut().extend(desired.labels().clone());
        object
            .annotations_mut()
            .extend(desired.annotations().clone());
        update(&mut object);

        // The object still has the UID and resource version it was fetched with,
        // so this can't change one that was edited or replaced since.
        match api.replace(&name, &post_params(), &object).await {
            Err(kube::Error::Api(err))
                if matches!(err.code, 404 | 409) && attempt < UPDATE_ATTEMPTS =>
            {
                attempt += 1;
            }
            result => return Ok(result?),
        }
    }
}

fn post_params() -> PostParams {
    PostParams {
        field_manager: Some(FIELD_MANAGER.to_string()),
        ..Default::default()
    }
}

/// Delete an object returned by [`get_owned`], along with its dependents.
pub async fn delete_owned<K>(api: &Api<K>, existing: &K) -> Result<(), ReconcileError>
where
    K: Resource + Clone + DeserializeOwned + std::fmt::Debug,
{
    // Background propagation is explicit because deleting a Job orphans its
    // Pods by default.
    let params = DeleteParams::background().preconditions(Preconditions {
        uid: existing.uid(),
        resource_version: None,
    });
    match api.delete(&existing.name_any(), &params).await {
        Err(kube::Error::Api(err)) if err.code == 404 => Ok(()),
        result => {
            result?;
            Ok(())
        }
    }
}

fn name_conflict(kind: &'static str, name: &str) -> ReconcileError {
    ReconcileError::NameConflict {
        kind,
        name: name.to_string(),
        // The other objects of a NetworkMatrix have names that aren't its own.
        owner: match kind {
            "ClusterPolicyReport" => "NetworkMatrix",
            _ => "NetworkAssertion",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::apimachinery::pkg::apis::meta::v1::OwnerReference;

    fn owned_by(uid: &str, controller: Option<bool>) -> ObjectMeta {
        ObjectMeta {
            owner_references: Some(vec![OwnerReference {
                uid: uid.to_string(),
                name: "assertion".to_string(),
                controller,
                ..Default::default()
            }]),
            ..Default::default()
        }
    }

    #[test]
    fn only_the_controller_uid_counts_as_ownership() {
        assert!(is_controlled_by(&owned_by("a", Some(true)), "a"));
        assert!(!is_controlled_by(&owned_by("b", Some(true)), "a"));
        assert!(!is_controlled_by(&owned_by("a", None), "a"));
        assert!(!is_controlled_by(&ObjectMeta::default(), "a"));
    }

    #[test]
    fn jobs_with_copied_labels_are_not_probe_jobs() {
        let job = |uid: &str| Job {
            metadata: owned_by(uid, Some(true)),
            ..Default::default()
        };
        let jobs = vec![
            job("assertion"),
            job("cronjob"),
            job("other"),
            Job::default(),
        ];
        let kept = jobs_controlled_by(jobs, &["assertion".to_string(), "cronjob".to_string()]);
        assert_eq!(kept.len(), 2);
    }
}
