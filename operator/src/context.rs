//! Shared operator context — configuration, Kubernetes client, and observability.

use std::collections::BTreeMap;
use std::num::NonZeroU32;

use k8s_openapi::api::core::v1::{
    Affinity, Capabilities, LocalObjectReference, PodSecurityContext, ResourceRequirements,
    SeccompProfile, SecurityContext, Toleration,
};
use kube::discovery::ApiResource;
use tokio::sync::OnceCell;

use crate::observability::OperatorObservability;

/// API group of the PolicyReport CRDs the operator writes its results to.
pub const POLICY_REPORT_GROUP: &str = "wgpolicyk8s.io";
/// Kind of the report resource written per NetworkAssertion.
pub const POLICY_REPORT_KIND: &str = "PolicyReport";
/// Kind of the report resource written per NetworkMatrix.
pub const CLUSTER_POLICY_REPORT_KIND: &str = "ClusterPolicyReport";
/// Versions the operator can write, most preferred first.
///
/// `convert_results_for_policy_report` emits the v1alpha2/v1beta1 result schema
/// (`result`, `properties`, `source`, `timestamp`); v1alpha1 uses `status`/`data`
/// instead and is deliberately not supported, since the API server would prune
/// those fields and leave each result without its outcome.
const POLICY_REPORT_SUPPORTED_VERSIONS: [&str; 2] = ["v1beta1", "v1alpha2"];

/// Errors resolving the PolicyReport API on the cluster.
#[derive(Debug, thiserror::Error)]
pub enum DiscoveryError {
    #[error(
        "the {POLICY_REPORT_GROUP} API group is not served by this cluster; install the \
         PolicyReport CRDs or enable `crds.groups.wgpolicyk8s` in the Helm chart"
    )]
    GroupMissing,

    #[error(
        "the {POLICY_REPORT_GROUP} API group is served (versions: {versions}) but none of the \
         versions this operator supports (v1beta1, v1alpha2) provides the {kind} kind"
    )]
    UnsupportedVersions {
        versions: String,
        kind: &'static str,
    },

    #[error("failed to discover the {POLICY_REPORT_GROUP} API group: {0}")]
    Kube(#[from] kube::Error),
}

/// Pick the PolicyReport version to write, given the versions the cluster serves.
///
/// Returns the most preferred supported version that is served, or `None` when
/// the cluster serves only versions with an incompatible result schema.
pub fn select_policy_report_version<'a>(served: &[&'a str]) -> Option<&'a str> {
    POLICY_REPORT_SUPPORTED_VERSIONS
        .iter()
        .find_map(|wanted| served.iter().find(|v| *v == wanted).copied())
}

/// Resolve the API resource of a kind of report from cluster discovery.
///
/// `wgpolicyk8s.io` is a shared API group whose CRDs are distributed by several
/// projects (netchecks, Kyverno, Trivy, Kubescape, ...) that serve different
/// version sets, so the version must not be hardcoded.
pub async fn discover_policy_report_resource(
    client: &kube::Client,
    kind: &'static str,
) -> Result<ApiResource, DiscoveryError> {
    let group = match kube::discovery::group(client, POLICY_REPORT_GROUP).await {
        Ok(group) => group,
        Err(kube::Error::Api(err)) if err.code == 404 => return Err(DiscoveryError::GroupMissing),
        Err(err) => return Err(DiscoveryError::Kube(err)),
    };

    let served: Vec<&str> = group.versions().collect();
    let has_kind = |version: &str| {
        group
            .versioned_resources(version)
            .into_iter()
            .find(|(ar, _)| ar.kind == kind)
            .map(|(ar, _)| ar)
    };

    // Most preferred supported version that is served *and* has the kind.
    POLICY_REPORT_SUPPORTED_VERSIONS
        .iter()
        .filter(|wanted| served.contains(wanted))
        .find_map(|version| has_kind(version))
        .ok_or_else(|| DiscoveryError::UnsupportedVersions {
            versions: served.join(", "),
            kind,
        })
}

/// Operator configuration loaded from environment variables.
#[derive(Clone, Debug)]
pub struct OperatorConfig {
    /// Container image repository for the netchecks probe.
    pub probe_image_repository: String,
    /// Container image tag for the netchecks probe.
    pub probe_image_tag: String,
    /// Image pull policy for the probe container.
    pub probe_image_pull_policy: String,
    /// Default resource requests/limits applied to probe containers.
    /// `None` means no resources stanza is set on created Jobs (cluster default).
    pub probe_resources: Option<ResourceRequirements>,
    /// Pod settings applied to every probe, before per-assertion overrides.
    pub probe_pod: ProbePodConfig,
    /// Image with the default harness and tools for an AgentCheck.
    pub agent_image: String,
    pub agent_image_pull_policy: String,
    /// The same as `probe_resources`, for the agent's container.
    pub agent_resources: Option<ResourceRequirements>,
    /// Maximum number of results stored in a PolicyReport.
    pub policy_report_max_results: usize,
}

impl OperatorConfig {
    /// Load configuration from environment variables with sensible defaults.
    pub fn from_env() -> Self {
        Self {
            probe_image_repository: std::env::var("PROBE_IMAGE_REPOSITORY")
                .unwrap_or_else(|_| "ghcr.io/hardbyte/netchecks".to_string()),
            probe_image_tag: std::env::var("PROBE_IMAGE_TAG")
                .unwrap_or_else(|_| "main".to_string()),
            probe_image_pull_policy: std::env::var("PROBE_IMAGE_PULL_POLICY")
                .unwrap_or_else(|_| "IfNotPresent".to_string()),
            probe_resources: parse_resources("PROBE_RESOURCES"),
            probe_pod: std::env::var("PROBE_POD_CONFIG")
                .map(|raw| ProbePodConfig::from_json(&raw))
                .unwrap_or_default(),
            agent_image: std::env::var("AGENT_IMAGE")
                .unwrap_or_else(|_| "ghcr.io/hardbyte/netchecks-agent:main".to_string()),
            agent_image_pull_policy: std::env::var("AGENT_IMAGE_PULL_POLICY")
                .unwrap_or_else(|_| "IfNotPresent".to_string()),
            agent_resources: parse_resources("AGENT_RESOURCES"),
            policy_report_max_results: std::env::var("POLICY_REPORT_MAX_RESULTS")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1000),
        }
    }
}

/// Parse JSON-encoded `ResourceRequirements` from an environment variable. Empty / unset / `{}` returns `None`; malformed JSON is logged
/// and treated as unset so a typo in Helm values can't crash-loop the operator.
fn parse_resources(variable: &str) -> Option<ResourceRequirements> {
    let raw = std::env::var(variable).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        return None;
    }
    match serde_json::from_str::<ResourceRequirements>(trimmed) {
        Ok(rr) => Some(rr),
        Err(err) => {
            tracing::warn!(
                error = %err,
                "{variable} is not valid JSON ResourceRequirements; ignoring"
            );
            None
        }
    }
}

/// Pod settings applied to every probe pod.
#[derive(Clone, Debug, PartialEq)]
pub struct ProbePodConfig {
    pub pod_security_context: PodSecurityContext,
    pub security_context: SecurityContext,
    pub image_pull_secrets: Vec<LocalObjectReference>,
    pub annotations: BTreeMap<String, String>,
    pub node_selector: BTreeMap<String, String>,
    pub tolerations: Vec<Toleration>,
    pub affinity: Option<Affinity>,
    /// How long a probe Job can take, including its retries.
    pub active_deadline_seconds: NonZeroU32,
    /// How long a probe waits before its first check.
    pub start_delay_seconds: u32,
    /// How long a probe waits before it repeats the checks that were blocked.
    pub recheck_delay_seconds: u32,
}

impl Default for ProbePodConfig {
    /// Security settings accepted by the `restricted` Pod Security Standard.
    ///
    /// No user or group ID is set because OpenShift assigns them per namespace;
    /// the probe image itself runs as a non-root user.
    fn default() -> Self {
        Self {
            pod_security_context: PodSecurityContext {
                run_as_non_root: Some(true),
                seccomp_profile: Some(SeccompProfile {
                    type_: "RuntimeDefault".to_string(),
                    localhost_profile: None,
                }),
                ..Default::default()
            },
            security_context: SecurityContext {
                allow_privilege_escalation: Some(false),
                capabilities: Some(Capabilities {
                    drop: Some(vec!["ALL".to_string()]),
                    add: None,
                }),
                read_only_root_filesystem: Some(true),
                ..Default::default()
            },
            image_pull_secrets: Vec::new(),
            annotations: BTreeMap::new(),
            node_selector: BTreeMap::new(),
            tolerations: Vec::new(),
            affinity: None,
            active_deadline_seconds: NonZeroU32::new(900).expect("not zero"),
            start_delay_seconds: 5,
            recheck_delay_seconds: 10,
        }
    }
}

impl ProbePodConfig {
    /// Parse the JSON object in `PROBE_POD_CONFIG`, keyed like `probeConfig` in
    /// the Helm values.
    ///
    /// Each setting is parsed on its own, and one that is missing or malformed
    /// keeps its default. A mistake can therefore not remove the security
    /// settings; they only change when valid replacements are given.
    pub fn from_json(raw: &str) -> Self {
        let defaults = Self::default();
        if raw.trim().is_empty() {
            return defaults;
        }
        let mut settings: serde_json::Map<String, serde_json::Value> = match serde_json::from_str(
            raw,
        ) {
            Ok(settings) => settings,
            Err(error) => {
                tracing::error!(%error, "PROBE_POD_CONFIG is not a JSON object; using defaults");
                return defaults;
            }
        };
        Self {
            pod_security_context: take_setting(
                &mut settings,
                "podSecurityContext",
                defaults.pod_security_context,
            ),
            security_context: take_setting(
                &mut settings,
                "securityContext",
                defaults.security_context,
            ),
            image_pull_secrets: take_setting(
                &mut settings,
                "imagePullSecrets",
                defaults.image_pull_secrets,
            ),
            annotations: take_setting(&mut settings, "podAnnotations", defaults.annotations),
            node_selector: take_setting(&mut settings, "nodeSelector", defaults.node_selector),
            tolerations: take_setting(&mut settings, "tolerations", defaults.tolerations),
            affinity: take_setting(&mut settings, "affinity", defaults.affinity)
                .filter(|affinity| *affinity != Affinity::default()),
            active_deadline_seconds: take_setting(
                &mut settings,
                "activeDeadlineSeconds",
                defaults.active_deadline_seconds,
            ),
            start_delay_seconds: take_setting(
                &mut settings,
                "startDelaySeconds",
                defaults.start_delay_seconds,
            ),
            recheck_delay_seconds: take_setting(
                &mut settings,
                "recheckDelaySeconds",
                defaults.recheck_delay_seconds,
            ),
        }
    }
}

/// Parse one setting, keeping the default if it is missing, null or malformed.
fn take_setting<T: serde::de::DeserializeOwned>(
    settings: &mut serde_json::Map<String, serde_json::Value>,
    key: &str,
    default: T,
) -> T {
    match settings.remove(key) {
        None | Some(serde_json::Value::Null) => default,
        Some(value) => serde_json::from_value(value).unwrap_or_else(|error| {
            tracing::error!(%error, "PROBE_POD_CONFIG has an invalid `{key}`; using the default");
            default
        }),
    }
}

/// Shared state for the operator, passed to every reconciliation.
pub struct OperatorContext {
    /// Kubernetes client for API calls.
    pub kube_client: kube::Client,
    /// Operator configuration.
    pub config: OperatorConfig,
    /// Health and metrics state.
    pub observability: OperatorObservability,
    /// PolicyReport API resource, discovered from the cluster on first use.
    policy_report_resource: OnceCell<ApiResource>,
    /// The same for ClusterPolicyReport.
    cluster_policy_report_resource: OnceCell<ApiResource>,
}

impl OperatorContext {
    pub fn new(
        kube_client: kube::Client,
        config: OperatorConfig,
        observability: OperatorObservability,
    ) -> Self {
        Self {
            kube_client,
            config,
            observability,
            policy_report_resource: OnceCell::new(),
            cluster_policy_report_resource: OnceCell::new(),
        }
    }

    /// The PolicyReport API resource served by this cluster.
    ///
    /// Discovered once and cached; a failed discovery is not cached so that a
    /// CRD installed after the operator started is picked up on the next call.
    pub async fn policy_report_resource(&self) -> Result<&ApiResource, DiscoveryError> {
        Self::resolve(
            &self.policy_report_resource,
            &self.kube_client,
            POLICY_REPORT_KIND,
        )
        .await
    }

    /// The ClusterPolicyReport API resource served by this cluster.
    pub async fn cluster_policy_report_resource(&self) -> Result<&ApiResource, DiscoveryError> {
        Self::resolve(
            &self.cluster_policy_report_resource,
            &self.kube_client,
            CLUSTER_POLICY_REPORT_KIND,
        )
        .await
    }

    async fn resolve<'a>(
        cell: &'a OnceCell<ApiResource>,
        client: &kube::Client,
        kind: &'static str,
    ) -> Result<&'a ApiResource, DiscoveryError> {
        cell.get_or_try_init(|| async {
            let resource = discover_policy_report_resource(client, kind).await?;
            tracing::info!(
                api_version = %resource.api_version,
                kind,
                "resolved report API version from cluster discovery"
            );
            Ok(resource)
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    static ENV_LOCK: Mutex<()> = Mutex::new(());

    #[test]
    fn policy_report_version_prefers_v1beta1() {
        let served = ["v1alpha1", "v1alpha2", "v1beta1"];
        assert_eq!(select_policy_report_version(&served), Some("v1beta1"));
    }

    #[test]
    fn policy_report_version_falls_back_to_kyverno_v1alpha2() {
        // Kyverno's CRDs serve only v1alpha2.
        assert_eq!(
            select_policy_report_version(&["v1alpha2"]),
            Some("v1alpha2")
        );
        assert_eq!(
            select_policy_report_version(&["v1alpha1", "v1alpha2"]),
            Some("v1alpha2")
        );
    }

    #[test]
    fn policy_report_version_rejects_incompatible_schemas() {
        // v1alpha1 results use `status`/`data`, which the operator does not emit.
        assert_eq!(select_policy_report_version(&["v1alpha1"]), None);
        assert_eq!(select_policy_report_version(&["v2", "v3"]), None);
        assert_eq!(select_policy_report_version(&[]), None);
    }

    #[test]
    fn config_defaults_are_reasonable() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        // Clear relevant env vars for test isolation
        unsafe {
            std::env::remove_var("PROBE_IMAGE_REPOSITORY");
            std::env::remove_var("PROBE_IMAGE_TAG");
            std::env::remove_var("PROBE_IMAGE_PULL_POLICY");
            std::env::remove_var("PROBE_RESOURCES");
            std::env::remove_var("PROBE_POD_CONFIG");
            std::env::remove_var("POLICY_REPORT_MAX_RESULTS");
        }
        let config = OperatorConfig::from_env();
        assert_eq!(config.probe_pod, ProbePodConfig::default());
        assert_eq!(config.probe_image_repository, "ghcr.io/hardbyte/netchecks");
        assert_eq!(config.probe_image_tag, "main");
        assert_eq!(config.probe_image_pull_policy, "IfNotPresent");
        assert!(config.probe_resources.is_none());
        assert_eq!(config.policy_report_max_results, 1000);
    }

    #[test]
    fn probe_resources_parses_valid_json() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        unsafe {
            std::env::set_var(
                "PROBE_RESOURCES",
                r#"{"requests":{"cpu":"20m","memory":"64Mi"},"limits":{"cpu":"100m","memory":"128Mi"}}"#,
            );
        }
        let config = OperatorConfig::from_env();
        let rr = config.probe_resources.expect("probe_resources set");
        assert_eq!(
            rr.requests
                .as_ref()
                .and_then(|m| m.get("cpu"))
                .map(|q| q.0.as_str()),
            Some("20m")
        );
        assert_eq!(
            rr.limits
                .as_ref()
                .and_then(|m| m.get("memory"))
                .map(|q| q.0.as_str()),
            Some("128Mi")
        );
        unsafe {
            std::env::remove_var("PROBE_RESOURCES");
        }
    }

    #[test]
    fn probe_resources_empty_object_is_none() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        unsafe {
            std::env::set_var("PROBE_RESOURCES", "{}");
        }
        let config = OperatorConfig::from_env();
        assert!(config.probe_resources.is_none());
        unsafe {
            std::env::remove_var("PROBE_RESOURCES");
        }
    }

    #[test]
    fn probe_resources_malformed_is_ignored() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        unsafe {
            std::env::set_var("PROBE_RESOURCES", "not-json");
        }
        let config = OperatorConfig::from_env();
        assert!(config.probe_resources.is_none());
        unsafe {
            std::env::remove_var("PROBE_RESOURCES");
        }
    }

    #[test]
    fn probe_pod_config_reads_every_setting() {
        let config = ProbePodConfig::from_json(
            r#"{
                "podSecurityContext": {"runAsNonRoot": true, "runAsUser": 1234},
                "securityContext": {"readOnlyRootFilesystem": false},
                "imagePullSecrets": [{"name": "registry"}],
                "podAnnotations": {"team": "network"},
                "nodeSelector": {"pool": "probes"},
                "tolerations": [{"key": "dedicated", "operator": "Exists"}],
                "affinity": {"nodeAffinity": {}},
                "activeDeadlineSeconds": 60,
                "startDelaySeconds": 0,
                "recheckDelaySeconds": 3
            }"#,
        );
        assert_eq!(config.pod_security_context.run_as_user, Some(1234));
        assert_eq!(config.pod_security_context.seccomp_profile, None);
        assert_eq!(
            config.security_context.read_only_root_filesystem,
            Some(false)
        );
        assert_eq!(config.image_pull_secrets[0].name, "registry");
        assert_eq!(config.annotations["team"], "network");
        assert_eq!(config.node_selector["pool"], "probes");
        assert_eq!(config.tolerations[0].key.as_deref(), Some("dedicated"));
        assert!(config.affinity.unwrap().node_affinity.is_some());
        assert_eq!(config.active_deadline_seconds.get(), 60);
        assert_eq!(config.start_delay_seconds, 0);
        assert_eq!(config.recheck_delay_seconds, 3);
    }

    #[test]
    fn malformed_probe_pod_config_keeps_the_security_defaults() {
        let defaults = ProbePodConfig::default();
        for raw in [
            "",
            "{",
            "[]",
            "null",
            "{}",
            r#"{"podSecurityContext": null, "securityContext": null, "affinity": {}}"#,
            r#"{"podSecurityContext": "none", "securityContext": {"runAsUser": "root"}}"#,
        ] {
            assert_eq!(ProbePodConfig::from_json(raw), defaults, "{raw}");
        }

        // One bad setting doesn't discard the others.
        let config = ProbePodConfig::from_json(
            r#"{"tolerations": "all", "securityContext": 1, "nodeSelector": {"a": "b"}}"#,
        );
        assert_eq!(config.security_context, defaults.security_context);
        assert_eq!(config.tolerations, []);
        assert_eq!(config.node_selector["a"], "b");

        for (deadline, delay) in [("0", "-1"), ("-1", "1.5"), ("null", "null")] {
            let config = ProbePodConfig::from_json(&format!(
                r#"{{"activeDeadlineSeconds": {deadline}, "startDelaySeconds": {delay}}}"#
            ));
            assert_eq!(config, defaults, "{deadline} {delay}");
        }
    }

    #[test]
    fn config_from_env_uses_overrides() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        unsafe {
            std::env::set_var("PROBE_IMAGE_REPOSITORY", "custom/repo");
            std::env::set_var("PROBE_IMAGE_TAG", "v1.2.3");
            std::env::set_var("PROBE_IMAGE_PULL_POLICY", "Always");
            std::env::set_var("POLICY_REPORT_MAX_RESULTS", "50");
        }
        let config = OperatorConfig::from_env();
        assert_eq!(config.probe_image_repository, "custom/repo");
        assert_eq!(config.probe_image_tag, "v1.2.3");
        assert_eq!(config.probe_image_pull_policy, "Always");
        assert_eq!(config.policy_report_max_results, 50);
        unsafe {
            std::env::remove_var("PROBE_IMAGE_REPOSITORY");
            std::env::remove_var("PROBE_IMAGE_TAG");
            std::env::remove_var("PROBE_IMAGE_PULL_POLICY");
            std::env::remove_var("POLICY_REPORT_MAX_RESULTS");
        }
    }

    #[test]
    fn config_invalid_max_results_falls_back_to_default() {
        let _guard = ENV_LOCK.lock().expect("env lock");
        unsafe {
            std::env::set_var("POLICY_REPORT_MAX_RESULTS", "not-a-number");
        }
        let config = OperatorConfig::from_env();
        assert_eq!(config.policy_report_max_results, 1000);
        unsafe {
            std::env::remove_var("POLICY_REPORT_MAX_RESULTS");
        }
    }
}
