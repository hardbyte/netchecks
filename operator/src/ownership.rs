//! Access to the objects an operator-managed resource owns.
//!
//! The ConfigMap, Job, CronJob and PolicyReport of a NetworkAssertion share its
//! name, so an unrelated object can already be using it. Every write goes
//! through this module, which only touches objects whose controller owner
//! reference carries the assertion's UID.

use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::Pod;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{FieldsV1, ManagedFieldsEntry, ObjectMeta};
use kube::api::{Api, DeleteParams, Patch, PatchParams, PostParams, Preconditions};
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

/// Keep the Pods controlled by this Job.
pub fn pods_controlled_by(pods: Vec<Pod>, job: &Job) -> Vec<Pod> {
    let uid = job.uid().unwrap_or_default();
    pods.into_iter()
        .filter(|pod| is_controlled_by(&pod.metadata, &uid))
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
    let params = PostParams {
        field_manager: Some(FIELD_MANAGER.to_string()),
        ..Default::default()
    };
    match api.create(&params, desired).await {
        Err(kube::Error::Api(err)) if err.reason == "AlreadyExists" => {
            Err(name_conflict(kind, &desired.name_any()))
        }
        result => Ok(result?),
    }
}

/// Create the object, or update `existing`, which must come from [`get_owned`].
pub async fn apply_owned<K>(
    api: &Api<K>,
    kind: &'static str,
    mut desired: K,
    existing: Option<&K>,
) -> Result<K, ReconcileError>
where
    K: Resource + Clone + DeserializeOwned + Serialize + std::fmt::Debug,
{
    let Some(existing) = existing else {
        return create_owned(api, kind, &desired).await;
    };
    let name = desired.name_any();

    if let Some(managed_fields) = claim_created_fields(existing.managed_fields()) {
        let patch = serde_json::json!({"metadata": {
            "uid": existing.uid(),
            "resourceVersion": existing.resource_version(),
            "managedFields": managed_fields,
        }});
        api.patch(&name, &PatchParams::default(), &Patch::Merge(patch))
            .await?;
    }

    // With the UID set, the API server rejects the patch if the object was
    // deleted or replaced since it was fetched, instead of creating it or
    // overwriting its replacement.
    desired.meta_mut().uid = existing.uid();
    let params = PatchParams::apply(FIELD_MANAGER).force();
    Ok(api.patch(&name, &params, &Patch::Apply(&desired)).await?)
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
    }
}

/// Make server-side apply own the fields the operator set when it created an object.
///
/// Apply only removes a field if no other manager entry owns it, and a create
/// is recorded as a separate entry. Without this, a field set at creation could
/// never be removed again. Returns `None` if there is nothing to change.
fn claim_created_fields(entries: &[ManagedFieldsEntry]) -> Option<Vec<ManagedFieldsEntry>> {
    let is_ours = |entry: &ManagedFieldsEntry, operation: &str| {
        entry.manager.as_deref() == Some(FIELD_MANAGER)
            && entry.operation.as_deref() == Some(operation)
            && entry.subresource.as_deref().unwrap_or_default().is_empty()
    };
    let (created, mut rest): (Vec<_>, Vec<_>) = entries
        .iter()
        .cloned()
        .partition(|entry| is_ours(entry, "Update"));
    let mut created = created.into_iter();
    let first = created.next()?;

    let mut applied = match rest.iter().position(|entry| is_ours(entry, "Apply")) {
        Some(index) => {
            let mut applied = rest.remove(index);
            merge_fields(&mut applied.fields_v1, first.fields_v1);
            applied
        }
        None => ManagedFieldsEntry {
            operation: Some("Apply".to_string()),
            ..first
        },
    };
    for entry in created {
        merge_fields(&mut applied.fields_v1, entry.fields_v1);
    }
    rest.push(applied);
    Some(rest)
}

fn merge_fields(into: &mut Option<FieldsV1>, from: Option<FieldsV1>) {
    fn merge(into: &mut serde_json::Value, from: serde_json::Value) {
        if let (Some(into), serde_json::Value::Object(from)) = (into.as_object_mut(), from) {
            for (key, value) in from {
                merge(into.entry(key).or_insert(serde_json::json!({})), value);
            }
        }
    }
    match (into.as_mut(), from) {
        (Some(into), Some(from)) => merge(&mut into.0, from.0),
        (None, from) => *into = from,
        (Some(_), None) => {}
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

    fn entry(manager: &str, operation: &str, fields: serde_json::Value) -> ManagedFieldsEntry {
        ManagedFieldsEntry {
            manager: Some(manager.to_string()),
            operation: Some(operation.to_string()),
            fields_v1: Some(FieldsV1(fields)),
            ..Default::default()
        }
    }

    #[test]
    fn created_fields_become_applied_fields() {
        let entries = [
            entry("someone", "Update", serde_json::json!({"f:other": {}})),
            entry(FIELD_MANAGER, "Update", serde_json::json!({"f:data": {}})),
        ];
        let claimed = claim_created_fields(&entries).unwrap();
        assert_eq!(claimed[0], entries[0]);
        assert_eq!(claimed[1].operation.as_deref(), Some("Apply"));
        assert_eq!(claimed[1].fields_v1, entries[1].fields_v1);
        assert_eq!(claim_created_fields(&claimed), None);
    }

    #[test]
    fn created_fields_merge_into_an_existing_apply_entry() {
        let entries = [
            entry(
                FIELD_MANAGER,
                "Apply",
                serde_json::json!({"f:a": {"f:x": {}}}),
            ),
            entry(
                FIELD_MANAGER,
                "Update",
                serde_json::json!({"f:a": {"f:y": {}}, "f:b": {}}),
            ),
        ];
        let claimed = claim_created_fields(&entries).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(
            claimed[0].fields_v1.as_ref().unwrap().0,
            serde_json::json!({"f:a": {"f:x": {}, "f:y": {}}, "f:b": {}})
        );
    }

    #[test]
    fn status_written_by_the_operator_is_left_alone() {
        let mut status = entry(FIELD_MANAGER, "Update", serde_json::json!({"f:status": {}}));
        status.subresource = Some("status".to_string());
        assert_eq!(claim_created_fields(&[status]), None);
    }
}
