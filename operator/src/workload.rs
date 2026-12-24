//! `spec.workloadRef`: give a probe pod the network identity of a live workload.

use k8s_openapi::api::apps::v1::{DaemonSet, Deployment, StatefulSet};
use k8s_openapi::api::core::v1::{Affinity, PodTemplateSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::ListParams;
use kube::{Api, Client};
use serde::{Deserialize, Serialize};

use crate::crd::is_object_name;
use crate::reconciler::ReconcileError;

/// A workload in the assertion's namespace.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct WorkloadRef {
    pub kind: WorkloadKind,
    pub name: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq)]
pub enum WorkloadKind {
    Deployment,
    StatefulSet,
    DaemonSet,
}

impl WorkloadRef {
    pub fn parse(value: &serde_json::Value) -> Result<Self, ReconcileError> {
        let workload: Self = serde_json::from_value(value.clone())
            .map_err(|err| ReconcileError::InvalidSpec(format!("spec.workloadRef: {err}")))?;
        if !is_object_name(&workload.name) {
            return Err(ReconcileError::InvalidSpec(
                "spec.workloadRef.name is not a valid name".into(),
            ));
        }
        Ok(workload)
    }

    /// Fetch the workload's pod template.
    pub async fn pod_template(
        &self,
        client: &Client,
        namespace: &str,
    ) -> Result<PodTemplateSpec, ReconcileError> {
        let client = client.clone();
        let template = match self.kind {
            WorkloadKind::Deployment => Api::<Deployment>::namespaced(client, namespace)
                .get_opt(&self.name)
                .await?
                .map(|workload| workload.spec.map(|spec| spec.template)),
            WorkloadKind::StatefulSet => Api::<StatefulSet>::namespaced(client, namespace)
                .get_opt(&self.name)
                .await?
                .map(|workload| workload.spec.map(|spec| spec.template)),
            WorkloadKind::DaemonSet => Api::<DaemonSet>::namespaced(client, namespace)
                .get_opt(&self.name)
                .await?
                .map(|workload| workload.spec.map(|spec| spec.template)),
        };
        let template = template
            .ok_or_else(|| ReconcileError::WorkloadNotFound {
                kind: self.kind,
                name: self.name.clone(),
            })?
            .unwrap_or_default();

        if uses_host_network(&template) {
            return Err(ReconcileError::UnsupportedWorkload(format!(
                "{:?} \"{}\" uses the host's network, which a probe pod doesn't, so a result would \
                 not apply to it",
                self.kind, self.name
            )));
        }
        Ok(template)
    }
}

/// The workloads in a namespace that a probe can stand in for.
pub async fn list_workloads(
    client: &Client,
    namespace: &str,
) -> Result<Vec<WorkloadRef>, kube::Error> {
    let params = ListParams::default();
    let deployments: Api<Deployment> = Api::namespaced(client.clone(), namespace);
    let stateful_sets: Api<StatefulSet> = Api::namespaced(client.clone(), namespace);
    let daemon_sets: Api<DaemonSet> = Api::namespaced(client.clone(), namespace);
    let (deployments, stateful_sets, daemon_sets) = tokio::try_join!(
        deployments.list(&params),
        stateful_sets.list(&params),
        daemon_sets.list(&params),
    )?;

    let deployments = deployments.items.into_iter().map(|workload| {
        let template = workload.spec.map(|spec| spec.template);
        (WorkloadKind::Deployment, workload.metadata, template)
    });
    let stateful_sets = stateful_sets.items.into_iter().map(|workload| {
        let template = workload.spec.map(|spec| spec.template);
        (WorkloadKind::StatefulSet, workload.metadata, template)
    });
    let daemon_sets = daemon_sets.items.into_iter().map(|workload| {
        let template = workload.spec.map(|spec| spec.template);
        (WorkloadKind::DaemonSet, workload.metadata, template)
    });
    Ok(deployments
        .chain(stateful_sets)
        .chain(daemon_sets)
        .filter(|(_, _, template)| !template.as_ref().is_some_and(uses_host_network))
        .map(|(kind, metadata, _)| WorkloadRef {
            kind,
            name: metadata.name.unwrap_or_default(),
        })
        .collect())
}

fn uses_host_network(template: &PodTemplateSpec) -> bool {
    template.spec.as_ref().and_then(|spec| spec.host_network) == Some(true)
}

/// Copy everything that affects how the network treats a pod.
///
/// Scheduling settings replace the ones configured for all probes, so that the
/// probe can run wherever the workload can.
pub fn copy_network_identity(workload: &PodTemplateSpec, probe: &mut PodTemplateSpec) {
    if let Some(from) = &workload.metadata {
        let to = probe.metadata.get_or_insert_with(ObjectMeta::default);
        for (key, value) in from.labels.iter().flatten() {
            to.labels
                .get_or_insert_default()
                .insert(key.clone(), value.clone());
        }
        for (key, value) in from.annotations.iter().flatten() {
            if !is_container_annotation(key) {
                to.annotations
                    .get_or_insert_default()
                    .insert(key.clone(), value.clone());
            }
        }
    }

    if let (Some(from), Some(to)) = (&workload.spec, &mut probe.spec) {
        to.service_account_name = from
            .service_account_name
            .clone()
            .or_else(|| from.service_account.clone());
        to.node_selector = from.node_selector.clone();
        to.tolerations = from.tolerations.clone();
        to.affinity = from.affinity.as_ref().and_then(without_anti_affinity);
        to.runtime_class_name = from.runtime_class_name.clone();
        to.dns_policy = from.dns_policy.clone();
        to.dns_config = from.dns_config.clone();
        to.host_aliases = from.host_aliases.clone();
    }
}

/// Annotations about the workload's containers, which the probe pod doesn't have.
///
/// The API server rejects AppArmor annotations that name a missing container.
fn is_container_annotation(key: &str) -> bool {
    key.starts_with("container.apparmor.security.beta.kubernetes.io/")
        || key.starts_with("kubectl.kubernetes.io/")
}

/// Workloads often use anti-affinity to keep their own replicas apart. The probe
/// has the same labels, so it could never be scheduled if every node runs one.
fn without_anti_affinity(affinity: &Affinity) -> Option<Affinity> {
    let affinity = Affinity {
        pod_anti_affinity: None,
        ..affinity.clone()
    };
    Some(affinity).filter(|affinity| *affinity != Affinity::default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn template(value: serde_json::Value) -> PodTemplateSpec {
        serde_json::from_value(value).unwrap()
    }

    #[test]
    fn parse_rejects_what_the_operator_cannot_honor() {
        let parse = |value| WorkloadRef::parse(&value);
        let workload = parse(serde_json::json!({"kind": "DaemonSet", "name": "agent"})).unwrap();
        assert_eq!(workload.kind, WorkloadKind::DaemonSet);

        for value in [
            serde_json::json!({"kind": "Pod", "name": "agent"}),
            serde_json::json!({"kind": "Deployment"}),
            serde_json::json!({"kind": "Deployment", "name": "a", "namespace": "other"}),
            serde_json::json!({"kind": "Deployment", "name": "../secrets/a"}),
            serde_json::json!("agent"),
        ] {
            assert!(
                matches!(parse(value.clone()), Err(ReconcileError::InvalidSpec(_))),
                "{value}"
            );
        }
    }

    #[test]
    fn network_settings_are_copied_and_the_rest_is_not() {
        let workload = template(serde_json::json!({
            "metadata": {
                "labels": {"app.kubernetes.io/name": "agent"},
                "annotations": {
                    "sidecar.istio.io/inject": "true",
                    "kubectl.kubernetes.io/restartedAt": "now",
                    "container.apparmor.security.beta.kubernetes.io/main": "runtime/default",
                },
            },
            "spec": {
                "serviceAccountName": "agent",
                "nodeSelector": {"pool": "agents"},
                "tolerations": [{"key": "agents"}],
                "affinity": {
                    "nodeAffinity": {},
                    "podAffinity": {},
                    "podAntiAffinity": {},
                },
                "runtimeClassName": "gvisor",
                "dnsPolicy": "None",
                "dnsConfig": {"nameservers": ["10.0.0.10"]},
                "hostAliases": [{"ip": "10.0.0.1", "hostnames": ["db"]}],
                "securityContext": {"runAsUser": 0},
                "volumes": [{"name": "data"}],
                "containers": [{"name": "main"}],
            },
        }));
        let mut probe = template(serde_json::json!({
            "metadata": {
                "labels": {"app.kubernetes.io/name": "netchecks", "kept": "yes"},
                "annotations": {"kept": "yes"},
            },
            "spec": {
                "nodeSelector": {"pool": "probes"},
                "securityContext": {"runAsNonRoot": true},
                "containers": [{"name": "netcheck"}],
            },
        }));

        copy_network_identity(&workload, &mut probe);
        assert_eq!(
            probe,
            template(serde_json::json!({
                "metadata": {
                    "labels": {"app.kubernetes.io/name": "agent", "kept": "yes"},
                    "annotations": {"sidecar.istio.io/inject": "true", "kept": "yes"},
                },
                "spec": {
                    "serviceAccountName": "agent",
                    "nodeSelector": {"pool": "agents"},
                    "tolerations": [{"key": "agents"}],
                    "affinity": {"nodeAffinity": {}, "podAffinity": {}},
                    "runtimeClassName": "gvisor",
                    "dnsPolicy": "None",
                    "dnsConfig": {"nameservers": ["10.0.0.10"]},
                    "hostAliases": [{"ip": "10.0.0.1", "hostnames": ["db"]}],
                    "securityContext": {"runAsNonRoot": true},
                    "containers": [{"name": "netcheck"}],
                },
            }))
        );
    }

    #[test]
    fn scheduling_defaults_give_way_to_an_unconstrained_workload() {
        let workload = template(serde_json::json!({"spec": {
            "affinity": {"podAntiAffinity": {}},
            "containers": [],
        }}));
        let mut probe = template(serde_json::json!({"spec": {
            "nodeSelector": {"pool": "probes"},
            "tolerations": [{"key": "probes"}],
            "containers": [],
        }}));
        copy_network_identity(&workload, &mut probe);
        assert_eq!(
            probe,
            template(serde_json::json!({"spec": {"containers": []}, "metadata": null}))
        );
    }
}
