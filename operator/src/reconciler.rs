//! Reconciliation logic for `NetworkAssertion` custom resources.
//!
//! Implements the core reconcile loop: validate spec, create ConfigMap with
//! rules, create Job/CronJob to run the probe, collect results from completed
//! pods, and upsert a PolicyReport.

use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use k8s_openapi::api::batch::v1::{CronJob, CronJobSpec, Job, JobSpec, JobTemplateSpec};
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapVolumeSource, Container, Pod, PodSpec, PodTemplateSpec, SecretVolumeSource,
    Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::{ObjectMeta, Time};
use kube::api::{
    Api, DeleteParams, DynamicObject, ListParams, LogParams, Patch, PatchParams, PostParams,
};
use kube::discovery::ApiResource;
use kube::runtime::controller::Action;
use kube::{Client, Resource, ResourceExt};
use tracing::info;

use crate::checks::{is_new_run, result_timestamp, update_checks, Execution};
use crate::context::{DiscoveryError, OperatorConfig, OperatorContext};
use crate::crd::{
    common_labels, CheckStatus, ContextSpec, NetworkAssertion, Rule, StatusCondition,
};

/// Errors that can occur during reconciliation.
#[derive(Debug, thiserror::Error)]
pub enum ReconcileError {
    #[error("invalid spec: {0}")]
    InvalidSpec(String),

    #[error("kubernetes API error: {0}")]
    Kube(#[from] kube::Error),

    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    #[error("failed to parse probe results: {0}")]
    ResultParse(String),

    #[error("missing namespace on NetworkAssertion")]
    MissingNamespace,

    #[error("cannot write PolicyReport: {0}")]
    PolicyReportDiscovery(#[from] DiscoveryError),
}

/// Main reconcile entry point, called by the kube-rs controller.
///
/// Wraps the inner reconciliation logic so that status conditions are always
/// updated on the NetworkAssertion, regardless of success or failure.
pub async fn reconcile(
    resource: Arc<NetworkAssertion>,
    ctx: Arc<OperatorContext>,
) -> Result<Action, ReconcileError> {
    let result = reconcile_inner(resource.clone(), ctx.clone()).await;

    // Update status conditions on the NetworkAssertion — best effort.
    let status_update = match &result {
        Ok(outcome) => update_status_success(&ctx.kube_client, &resource, outcome).await,
        Err(err) => update_status_error(&ctx.kube_client, &resource, err).await,
    };
    if let Err(status_err) = status_update {
        tracing::warn!(%status_err, "failed to update NetworkAssertion status");
    }

    result.map(|outcome| outcome.action)
}

/// Outcome of a successful reconciliation, carrying data needed for status.
struct ReconcileOutcome {
    action: Action,
    job_name: String,
    probe: ProbeState,
    checks: Option<Vec<CheckStatus>>,
}

/// What the probe Jobs of an assertion currently say about it.
#[derive(Debug, PartialEq)]
enum ProbeState {
    /// No run has finished yet. `last_attempt` describes the most recent
    /// failed attempt if the Job is being retried.
    Waiting { last_attempt: Option<String> },
    /// The latest finished run reported results.
    Completed { summary: serde_json::Value },
    /// The latest run ended, or never started, without reporting results.
    Failed {
        summary: serde_json::Value,
        message: String,
        execution: Execution,
    },
}

/// Inner reconciliation logic.
async fn reconcile_inner(
    resource: Arc<NetworkAssertion>,
    ctx: Arc<OperatorContext>,
) -> Result<ReconcileOutcome, ReconcileError> {
    let name = resource.name_any();
    let namespace = resource
        .namespace()
        .ok_or(ReconcileError::MissingNamespace)?;

    let guard = ctx.observability.start_reconcile();
    ctx.observability.record_assertion_count(&name);
    info!(name, namespace, "reconciling NetworkAssertion");

    // Validate
    if resource.spec.rules.is_empty() {
        guard.record_result("error", "InvalidSpec");
        return Err(ReconcileError::InvalidSpec(
            "rules must not be empty".into(),
        ));
    }

    // Step 1: Ensure ConfigMap with probe rules config
    ensure_config_map(&ctx.kube_client, &resource, &namespace).await?;

    // Step 2: Ensure Job or CronJob
    if let Some(schedule) = &resource.spec.schedule {
        ensure_cron_job(
            &ctx.kube_client,
            &resource,
            &namespace,
            schedule,
            &ctx.config,
        )
        .await?;
    } else {
        ensure_job(&ctx.kube_client, &resource, &namespace, &ctx.config).await?;
        // Clean up any stale CronJob left from a previous scheduled config
        delete_stale_cronjob(&ctx.kube_client, &name, &namespace).await?;
    }

    // Step 3: Process finished and overdue probe jobs
    let ProbeOutcome {
        state: probe,
        checks,
        recheck_after,
    } = process_probe_jobs(&ctx, &resource, &namespace).await?;

    guard.record_result("success", "Reconciled");

    // Determine requeue interval
    let requeue_after = if resource.spec.schedule.is_some() {
        // Scheduled assertion — owns(cronjobs) provides event-driven updates;
        // this requeue is a safety net.
        Duration::from_secs(300)
    } else if !matches!(probe, ProbeState::Waiting { .. }) {
        // One-time job finished and its outcome is recorded — slow requeue
        Duration::from_secs(3600)
    } else {
        // One-time job still running — requeue to check again
        // (also triggered earlier via owns() on Job changes)
        Duration::from_secs(60)
    };
    // Nothing changes in the cluster when a probe exceeds its start deadline.
    let requeue_after = recheck_after.map_or(requeue_after, |after| after.min(requeue_after));

    Ok(ReconcileOutcome {
        action: Action::requeue(requeue_after),
        job_name: name,
        probe,
        checks,
    })
}

/// Error policy: determines requeue delay after reconciliation failure.
pub fn error_policy(
    _resource: Arc<NetworkAssertion>,
    error: &ReconcileError,
    _ctx: Arc<OperatorContext>,
) -> Action {
    tracing::error!(%error, "reconciliation failed");
    match error {
        ReconcileError::InvalidSpec(_) => Action::requeue(Duration::from_secs(300)),
        ReconcileError::ResultParse(_) => Action::requeue(Duration::from_secs(60)),
        // Usually a missing/foreign CRD; give an operator time to install it.
        ReconcileError::PolicyReportDiscovery(_) => Action::requeue(Duration::from_secs(60)),
        _ => Action::requeue(Duration::from_secs(30)),
    }
}

// ---------------------------------------------------------------------------
// Status updates
// ---------------------------------------------------------------------------

/// Build a `StatusCondition` with the current timestamp.
fn build_condition(status: &str, reason: &str, message: &str) -> StatusCondition {
    StatusCondition {
        condition_type: "Reconciled".to_string(),
        status: status.to_string(),
        reason: reason.to_string(),
        message: message.to_string(),
        last_transition_time: chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    }
}

/// Format a summary map into a human-readable message like "3 passed, 1 failed".
fn format_summary_message(summary: &serde_json::Value) -> String {
    let map = match summary.as_object() {
        Some(m) if !m.is_empty() => m,
        _ => return "No results yet".to_string(),
    };

    let parts: Vec<String> = ["pass", "fail", "warn", "error", "skip"]
        .iter()
        .filter_map(|key| {
            map.get(*key)
                .and_then(|v| v.as_i64())
                .filter(|&count| count > 0)
                .map(|count| format!("{count} {key}"))
        })
        .collect();

    if parts.is_empty() {
        "No results yet".to_string()
    } else {
        parts.join(", ")
    }
}

/// Build the status condition and result summary for a probe state.
fn status_for_probe(probe: &ProbeState) -> (StatusCondition, Option<&serde_json::Value>) {
    match probe {
        ProbeState::Completed { summary } => (
            build_condition("True", "ProbeComplete", &format_summary_message(summary)),
            Some(summary),
        ),
        ProbeState::Failed {
            summary,
            message,
            execution,
        } => {
            let reason = match execution {
                Execution::Ran => "ProbeFailed",
                Execution::NeverStarted => "ProbeNotStarted",
            };
            (build_condition("False", reason, message), Some(summary))
        }
        ProbeState::Waiting { last_attempt: None } => (
            build_condition(
                "Unknown",
                "Progressing",
                "Probe job created, waiting for results",
            ),
            None,
        ),
        ProbeState::Waiting {
            last_attempt: Some(attempt),
        } => (
            build_condition("Unknown", "Progressing", &format!("{attempt} Retrying.")),
            None,
        ),
    }
}

/// Turn a summary into a merge patch that replaces the previous one.
///
/// A summary omits zero counts, and a merge patch keeps keys it doesn't
/// mention, so counts from an earlier run have to be removed with nulls.
fn summary_merge_patch(summary: &serde_json::Value) -> serde_json::Value {
    ["pass", "fail", "warn", "error", "skip"]
        .into_iter()
        .map(|key| (key.to_string(), summary[key].clone()))
        .collect::<serde_json::Map<_, _>>()
        .into()
}

/// Update the NetworkAssertion status after a successful reconciliation.
async fn update_status_success(
    client: &Client,
    na: &NetworkAssertion,
    outcome: &ReconcileOutcome,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let namespace = na.namespace().ok_or(ReconcileError::MissingNamespace)?;
    let generation = na.metadata.generation;

    let (condition, summary) = status_for_probe(&outcome.probe);

    let mut status_patch = serde_json::json!({
        "status": {
            "observedGeneration": generation,
            "jobName": outcome.job_name,
            "conditions": [condition],
            "summary": summary.map(summary_merge_patch),
        }
    });
    if let Some(checks) = &outcome.checks {
        status_patch["status"]["checks"] = serde_json::to_value(checks)?;
    }

    let na_api: Api<NetworkAssertion> = Api::namespaced(client.clone(), &namespace);
    na_api
        .patch_status(&name, &PatchParams::default(), &Patch::Merge(status_patch))
        .await?;

    tracing::debug!(
        name,
        namespace,
        reason = condition.reason,
        "updated NetworkAssertion status"
    );
    Ok(())
}

/// Update the NetworkAssertion status after a reconciliation error.
async fn update_status_error(
    client: &Client,
    na: &NetworkAssertion,
    error: &ReconcileError,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let Some(namespace) = na.namespace() else {
        return Ok(()); // Can't update status without namespace
    };

    let reason = match error {
        ReconcileError::InvalidSpec(_) => "InvalidSpec",
        ReconcileError::ResultParse(_) => "ResultParseError",
        ReconcileError::PolicyReportDiscovery(_) => "PolicyReportApiUnavailable",
        _ => "ReconcileError",
    };

    let condition = build_condition("False", reason, &error.to_string());

    let status_patch = serde_json::json!({
        "status": {
            "conditions": [condition],
        }
    });

    let na_api: Api<NetworkAssertion> = Api::namespaced(client.clone(), &namespace);
    na_api
        .patch_status(&name, &PatchParams::default(), &Patch::Merge(status_patch))
        .await?;

    tracing::debug!(
        name,
        namespace,
        reason,
        "updated NetworkAssertion status (error)"
    );
    Ok(())
}

// ---------------------------------------------------------------------------
// ConfigMap
// ---------------------------------------------------------------------------

/// Create or update the ConfigMap containing the netchecks CLI config.
async fn ensure_config_map(
    client: &Client,
    na: &NetworkAssertion,
    namespace: &str,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let cm_api: Api<ConfigMap> = Api::namespaced(client.clone(), namespace);

    let cli_config = build_cli_config(&na.spec.rules, &na.spec.context);
    let config_json = serde_json::to_string(&cli_config)?;

    let labels = common_labels(&name);
    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    let config_map = ConfigMap {
        metadata: ObjectMeta {
            name: Some(name.clone()),
            namespace: Some(namespace.to_string()),
            labels: Some(labels),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        data: Some(BTreeMap::from([("config.json".to_string(), config_json)])),
        ..Default::default()
    };

    cm_api
        .patch(
            &name,
            &PatchParams::apply("netchecks-operator").force(),
            &Patch::Apply(config_map),
        )
        .await?;

    tracing::debug!(name, namespace, "ensured ConfigMap");
    Ok(())
}

/// Build the netchecks CLI config JSON from rules and context definitions.
fn build_cli_config(rules: &[Rule], contexts: &[ContextSpec]) -> serde_json::Value {
    let cli_contexts: Vec<serde_json::Value> =
        contexts.iter().map(transform_context_for_config).collect();

    let assertions: Vec<serde_json::Value> = rules
        .iter()
        .map(|rule| {
            serde_json::json!({
                "name": rule.name,
                "rules": [transform_rule_for_config(rule)],
            })
        })
        .collect();

    serde_json::json!({
        "contexts": cli_contexts,
        "assertions": assertions,
    })
}

/// Transform a Rule for the netchecks CLI config format.
///
/// Moves `validate.pattern` to a top-level `validation` key if present.
fn transform_rule_for_config(rule: &Rule) -> serde_json::Value {
    let mut value = serde_json::to_value(rule).expect("Rule serialization should not fail");

    if let Some(validate) = value.get("validate") {
        if let Some(pattern) = validate.get("pattern").cloned() {
            value
                .as_object_mut()
                .unwrap()
                .get_mut("validate")
                .unwrap()
                .as_object_mut()
                .unwrap()
                .remove("pattern");
            value
                .as_object_mut()
                .unwrap()
                .insert("validation".to_string(), pattern);
        }
    }

    value
}

/// Transform a ContextSpec for the netchecks CLI config format.
fn transform_context_for_config(context: &ContextSpec) -> serde_json::Value {
    let mut result = serde_json::json!({"name": context.name});

    if context.config_map.is_some() || context.secret.is_some() {
        result["type"] = serde_json::json!("directory");
        result["path"] = serde_json::json!(format!("/mnt/{}", context.name));
    } else if let Some(inline) = &context.inline {
        result["type"] = serde_json::json!("inline");
        result["data"] = inline.clone();
    }

    result
}

// ---------------------------------------------------------------------------
// Job / CronJob
// ---------------------------------------------------------------------------

/// Ensure a one-time Job exists for this assertion.
///
/// If the spec generation changed, the old Job is deleted and a new one created.
async fn ensure_job(
    client: &Client,
    na: &NetworkAssertion,
    namespace: &str,
    config: &OperatorConfig,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let generation = na.metadata.generation.unwrap_or(0).to_string();
    let jobs_api: Api<Job> = Api::namespaced(client.clone(), namespace);

    match jobs_api.get(&name).await {
        Ok(existing) => {
            let existing_gen = existing
                .metadata
                .annotations
                .as_ref()
                .and_then(|a| a.get("netchecks.io/spec-generation"))
                .cloned()
                .unwrap_or_default();

            if existing_gen == generation {
                tracing::debug!(name, namespace, "Job already current");
                return Ok(());
            }

            // Spec changed, delete old job
            tracing::info!(name, namespace, "spec changed, recreating Job");
            let _ = jobs_api.delete(&name, &DeleteParams::default()).await;
        }
        Err(kube::Error::Api(err)) if err.code == 404 => {
            // No job exists, will create
        }
        Err(err) => return Err(err.into()),
    }

    let job = build_job(na, config)?;
    jobs_api.create(&PostParams::default(), &job).await?;

    tracing::info!(name, namespace, "created Job");
    Ok(())
}

/// Ensure a CronJob exists for this scheduled assertion.
async fn ensure_cron_job(
    client: &Client,
    na: &NetworkAssertion,
    namespace: &str,
    schedule: &str,
    config: &OperatorConfig,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let cronjobs_api: Api<CronJob> = Api::namespaced(client.clone(), namespace);

    let cron_job = build_cron_job(na, config, schedule)?;

    cronjobs_api
        .patch(
            &name,
            &PatchParams::apply("netchecks-operator").force(),
            &Patch::Apply(cron_job),
        )
        .await?;

    tracing::info!(name, namespace, schedule, "ensured CronJob");
    Ok(())
}

/// Delete any stale CronJob left when a scheduled assertion becomes one-shot.
async fn delete_stale_cronjob(
    client: &Client,
    name: &str,
    namespace: &str,
) -> Result<(), ReconcileError> {
    let cronjobs_api: Api<CronJob> = Api::namespaced(client.clone(), namespace);

    match cronjobs_api.get(name).await {
        Ok(_) => {
            tracing::info!(name, namespace, "deleting stale CronJob (schedule removed)");
            cronjobs_api.delete(name, &DeleteParams::default()).await?;
        }
        Err(kube::Error::Api(err)) if err.code == 404 => {
            // No stale CronJob — nothing to do
        }
        Err(err) => return Err(err.into()),
    }

    Ok(())
}

/// Build a one-time Job for a NetworkAssertion.
fn build_job(na: &NetworkAssertion, config: &OperatorConfig) -> Result<Job, ReconcileError> {
    let name = na.name_any();
    let labels = common_labels(&name);

    let generation = na.metadata.generation.unwrap_or(0).to_string();
    let mut annotations = BTreeMap::new();
    annotations.insert("netchecks.io/spec-generation".to_string(), generation);

    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: na.namespace(),
            labels: Some(labels),
            annotations: Some(annotations),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: Some(build_job_spec(na, config)),
        ..Default::default()
    })
}

/// Build a CronJob for a scheduled NetworkAssertion.
fn build_cron_job(
    na: &NetworkAssertion,
    config: &OperatorConfig,
    schedule: &str,
) -> Result<CronJob, ReconcileError> {
    let name = na.name_any();
    let labels = common_labels(&name);

    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    Ok(CronJob {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: na.namespace(),
            labels: Some(labels),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: CronJobSpec {
            schedule: schedule.to_string(),
            job_template: JobTemplateSpec {
                metadata: None,
                spec: Some(build_job_spec(na, config)),
            },
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Build the JobSpec (shared between Job and CronJob).
fn build_job_spec(na: &NetworkAssertion, config: &OperatorConfig) -> JobSpec {
    let name = na.name_any();
    let mut probe_labels = common_labels(&name);
    probe_labels.insert(
        "app.kubernetes.io/component".to_string(),
        "probe".to_string(),
    );

    // Build volumes and volume mounts
    let mut volumes = vec![Volume {
        name: "netcheck-rules".to_string(),
        config_map: Some(ConfigMapVolumeSource {
            name: name.clone(),
            ..Default::default()
        }),
        ..Default::default()
    }];
    let mut volume_mounts = vec![VolumeMount {
        name: "netcheck-rules".to_string(),
        mount_path: "/netcheck".to_string(),
        ..Default::default()
    }];

    // Add volumes for each context data source
    for ctx in &na.spec.context {
        if let Some(cm_ref) = &ctx.config_map {
            let cm_name = cm_ref
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&ctx.name);
            let mut cm_source = ConfigMapVolumeSource {
                name: cm_name.to_string(),
                ..Default::default()
            };
            // Preserve optional ConfigMap volume fields (items, optional, defaultMode)
            if let Some(optional) = cm_ref.get("optional").and_then(|v| v.as_bool()) {
                cm_source.optional = Some(optional);
            }
            if let Some(default_mode) = cm_ref.get("defaultMode").and_then(|v| v.as_i64()) {
                cm_source.default_mode = Some(default_mode as i32);
            }
            if let Some(items) = cm_ref.get("items") {
                if let Ok(key_to_paths) = serde_json::from_value(items.clone()) {
                    cm_source.items = Some(key_to_paths);
                }
            }
            volumes.push(Volume {
                name: ctx.name.clone(),
                config_map: Some(cm_source),
                ..Default::default()
            });
            volume_mounts.push(VolumeMount {
                name: ctx.name.clone(),
                mount_path: format!("/mnt/{}", ctx.name),
                ..Default::default()
            });
        } else if let Some(secret_ref) = &ctx.secret {
            let secret_name = secret_ref
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&ctx.name);
            let mut secret_source = SecretVolumeSource {
                secret_name: Some(secret_name.to_string()),
                ..Default::default()
            };
            // Preserve optional Secret volume fields (items, optional, defaultMode)
            if let Some(optional) = secret_ref.get("optional").and_then(|v| v.as_bool()) {
                secret_source.optional = Some(optional);
            }
            if let Some(default_mode) = secret_ref.get("defaultMode").and_then(|v| v.as_i64()) {
                secret_source.default_mode = Some(default_mode as i32);
            }
            if let Some(items) = secret_ref.get("items") {
                if let Ok(key_to_paths) = serde_json::from_value(items.clone()) {
                    secret_source.items = Some(key_to_paths);
                }
            }
            volumes.push(Volume {
                name: ctx.name.clone(),
                secret: Some(secret_source),
                ..Default::default()
            });
            volume_mounts.push(VolumeMount {
                name: ctx.name.clone(),
                mount_path: format!("/mnt/{}", ctx.name),
                ..Default::default()
            });
        }
        // Inline contexts don't need volumes — they're in the ConfigMap config
    }

    // Build probe command
    let mut command = vec![
        "netcheck".to_string(),
        "run".to_string(),
        "--config".to_string(),
        "/netcheck/config.json".to_string(),
    ];
    if na.spec.disable_redaction {
        command.push("--disable-redaction".to_string());
    }

    let container = Container {
        name: "netcheck".to_string(),
        image: Some(format!(
            "{}:{}",
            config.probe_image_repository, config.probe_image_tag
        )),
        image_pull_policy: Some(config.probe_image_pull_policy.clone()),
        command: Some(command),
        volume_mounts: Some(volume_mounts),
        resources: config.probe_resources.clone(),
        ..Default::default()
    };

    let mut pod_template = PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: Some(probe_labels),
            ..Default::default()
        }),
        spec: Some(PodSpec {
            restart_policy: Some("Never".to_string()),
            containers: vec![container],
            volumes: Some(volumes),
            ..Default::default()
        }),
    };

    // Apply template overrides from the NetworkAssertion spec
    if let Some(overrides) = &na.spec.template {
        apply_template_overrides(&mut pod_template, overrides);
    }

    JobSpec {
        template: pod_template,
        backoff_limit: Some(4),
        ..Default::default()
    }
}

/// Apply user-provided template overrides to the pod template.
///
/// Supports metadata labels/annotations and the spec fields serviceAccountName,
/// nodeSelector and runtimeClassName. Anything else in the template is ignored.
fn apply_template_overrides(pod_template: &mut PodTemplateSpec, overrides: &serde_json::Value) {
    if let Some(meta_overrides) = overrides.get("metadata") {
        let metadata = pod_template
            .metadata
            .get_or_insert_with(ObjectMeta::default);

        if let Some(extra_labels) = meta_overrides.get("labels").and_then(|v| v.as_object()) {
            let labels = metadata.labels.get_or_insert_with(BTreeMap::new);
            for (key, val) in extra_labels {
                if let Some(string_val) = val.as_str() {
                    labels.insert(key.clone(), string_val.to_string());
                }
            }
        }

        if let Some(extra_annotations) = meta_overrides
            .get("annotations")
            .and_then(|v| v.as_object())
        {
            let annotations = metadata.annotations.get_or_insert_with(BTreeMap::new);
            for (key, val) in extra_annotations {
                if let Some(string_val) = val.as_str() {
                    annotations.insert(key.clone(), string_val.to_string());
                }
            }
        }
    }

    if let Some(spec_overrides) = overrides.get("spec") {
        if let Some(pod_spec) = &mut pod_template.spec {
            if let Some(sa_name) = spec_overrides
                .get("serviceAccountName")
                .and_then(|v| v.as_str())
            {
                pod_spec.service_account_name = Some(sa_name.to_string());
            }

            if let Some(runtime_class) = spec_overrides
                .get("runtimeClassName")
                .and_then(|v| v.as_str())
            {
                pod_spec.runtime_class_name = Some(runtime_class.to_string());
            }

            if let Some(node_selector) = spec_overrides
                .get("nodeSelector")
                .and_then(|v| v.as_object())
            {
                let mut selector = BTreeMap::new();
                for (key, val) in node_selector {
                    if let Some(string_val) = val.as_str() {
                        selector.insert(key.clone(), string_val.to_string());
                    }
                }
                pod_spec.node_selector = Some(selector);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Result processing
// ---------------------------------------------------------------------------

/// Whether a Job has the given condition type set to `True`.
fn job_has_condition(job: &Job, condition_type: &str) -> bool {
    job.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c.type_ == condition_type && c.status == "True")
        })
}

/// The latest run of an assertion whose outcome is known.
#[derive(Debug)]
enum LatestRun<'a> {
    /// The Job completed or gave up.
    Finished(&'a Job),
    /// The probe exceeded its start deadline at `overdue_since`.
    NeverStarted {
        job: &'a Job,
        overdue_since: DateTime<Utc>,
        message: String,
    },
}

fn to_utc(time: &Time) -> DateTime<Utc> {
    DateTime::from_timestamp(time.0.as_second(), 0).unwrap_or_default()
}

/// Whether the outcome of a Job is final.
fn job_is_finished(job: &Job) -> bool {
    job_has_condition(job, "Complete") || job_has_condition(job, "Failed")
}

/// The Jobs that aren't being deleted, most recently created first.
fn newest_first(mut jobs: Vec<Job>) -> Vec<Job> {
    jobs.retain(|j| j.metadata.deletion_timestamp.is_none());
    jobs.sort_by_key(|j| Reverse(j.metadata.creation_timestamp.clone()));
    jobs
}

/// Since when a Job has been waiting for its probe to start, and why.
///
/// Returns `None` if the probe is running, or if it ran and is being retried.
fn waiting_to_start(job: &Job, pods: &[Pod]) -> Option<(DateTime<Utc>, String)> {
    let status = job.status.as_ref()?;
    let Some(pod) = pods
        .iter()
        .max_by_key(|p| p.metadata.creation_timestamp.clone())
    else {
        // Kubernetes refuses to create the pod, for example because its runtime
        // class doesn't exist. Only the Job's events say why.
        let attempted = status.failed.unwrap_or(0) > 0;
        // Unset while the Job is suspended.
        let started = status.start_time.as_ref().filter(|_| !attempted)?;
        return Some((
            to_utc(started),
            format!(
                "No pod could be created. See the events of job {}.",
                job.name_any()
            ),
        ));
    };

    let pod_status = pod.status.as_ref();
    let phase = pod_status.and_then(|s| s.phase.as_deref());
    if phase.is_some_and(|phase| phase != "Pending") {
        return None;
    }
    let container_reason = pod_status
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|statuses| {
            statuses
                .iter()
                .find_map(|c| c.state.as_ref()?.waiting.as_ref()?.reason.as_deref())
        });
    let scheduling_reason = pod_status
        .and_then(|s| s.conditions.as_ref())
        .and_then(|conditions| {
            conditions
                .iter()
                .find(|c| c.type_ == "PodScheduled" && c.status == "False")?
                .reason
                .as_deref()
        });
    let reason = container_reason
        .or(scheduling_reason)
        .map(|reason| format!("Waiting on {reason}. "))
        .unwrap_or_default();
    Some((
        to_utc(pod.metadata.creation_timestamp.as_ref()?),
        format!("{reason}See the events of pod {}.", pod.name_any()),
    ))
}

/// The newest pod in the given phase.
fn latest_pod_in_phase<'a>(pods: &'a [Pod], phase: &str) -> Option<&'a Pod> {
    pods.iter()
        .filter(|p| p.status.as_ref().and_then(|s| s.phase.as_deref()) == Some(phase))
        .max_by_key(|p| p.metadata.creation_timestamp.clone())
}

/// Label selector matching only the pods created by this Job.
fn job_pod_selector(job: &Job) -> String {
    job.spec
        .as_ref()
        .and_then(|s| s.selector.as_ref())
        .and_then(|s| s.match_labels.as_ref())
        .map(|labels| {
            labels
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join(",")
        })
        .unwrap_or_else(|| format!("job-name={}", job.name_any()))
}

/// Explain why a probe did not report results.
///
/// Points at the pod's logs rather than quoting them, because probe output can
/// contain request data that is redacted from normal results.
fn describe_probe_failure(job: &Job, pods: &[Pod]) -> String {
    let Some(pod) = latest_pod_in_phase(pods, "Failed") else {
        return format!(
            "Probe job {} failed before reporting results.",
            job.name_any()
        );
    };
    let status = pod.status.as_ref();
    let terminated = status
        .and_then(|s| s.container_statuses.as_ref())
        .and_then(|statuses| {
            statuses
                .iter()
                .find_map(|c| c.state.as_ref()?.terminated.as_ref())
        });

    let cause = match (terminated, status.and_then(|s| s.reason.as_deref())) {
        (_, Some(reason)) => format!(" ({reason})"),
        (Some(t), None) => match t.reason.as_deref() {
            Some(reason) if reason != "Error" => format!(" ({reason}, exit code {})", t.exit_code),
            _ => format!(" (exit code {})", t.exit_code),
        },
        (None, None) => String::new(),
    };
    format!(
        "Probe failed before reporting results{cause}. See the logs of pod {}.",
        pod.name_any()
    )
}

/// Build probe output that marks every rule as `error`.
///
/// Uses the same shape as the CLI output so it takes the same path into the
/// PolicyReport as real results.
fn failed_probe_results(
    rules: &[Rule],
    message: &str,
    finished_at: Option<String>,
) -> serde_json::Value {
    let assertions: Vec<serde_json::Value> = rules
        .iter()
        .map(|rule| {
            let mut result = serde_json::json!({
                "name": rule.name,
                "status": "error",
                "message": message,
                "spec": {"type": rule.fields.get("type")},
                "data": {},
            });
            if let Some(finished_at) = &finished_at {
                result["data"]["endTimestamp"] = serde_json::json!(finished_at);
            }
            serde_json::json!({"name": rule.name, "results": [result]})
        })
        .collect();
    serde_json::json!({"assertions": assertions})
}

/// When the Job gave up, as an RFC 3339 string.
fn job_failed_at(job: &Job) -> Option<String> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "Failed")?
        .last_transition_time
        .as_ref()
        .map(|t| t.0.to_string())
}

/// The latest run whose outcome is known, or when to look again.
///
/// The outcome of a run is final once its Job has finished. A Job whose probe
/// can't start never finishes by itself, so it counts once it exceeds the start
/// deadline: skipping it would leave an older result standing as if it were
/// current. The Job is left alone, and replaces the error with its results if
/// the probe starts after all.
async fn find_latest_run<'a, F>(
    jobs_newest_first: &'a [Job],
    start_deadline: Duration,
    now: DateTime<Utc>,
    list_pods: impl Fn(String) -> F,
) -> Result<(Option<LatestRun<'a>>, Option<Duration>), ReconcileError>
where
    F: Future<Output = Result<Vec<Pod>, ReconcileError>>,
{
    let mut recheck_after: Option<Duration> = None;
    for job in jobs_newest_first {
        if job_is_finished(job) {
            return Ok((Some(LatestRun::Finished(job)), recheck_after));
        }
        let pods = list_pods(job_pod_selector(job)).await?;
        let Some((waiting_since, cause)) = waiting_to_start(job, &pods) else {
            continue;
        };
        let overdue_since = waiting_since + start_deadline;
        if let Ok(remaining) = (overdue_since - now).to_std() {
            // Rounded up, so that the deadline has passed at the next look.
            let remaining = remaining + Duration::from_secs(1);
            recheck_after = Some(recheck_after.map_or(remaining, |other| other.min(remaining)));
            continue;
        }
        let message = format!(
            "Probe did not start within {} seconds. {cause}",
            start_deadline.as_secs()
        );
        let run = LatestRun::NeverStarted {
            job,
            overdue_since,
            message,
        };
        return Ok((Some(run), recheck_after));
    }
    Ok((None, recheck_after))
}

/// What a look at the probe Jobs of an assertion found.
struct ProbeOutcome {
    state: ProbeState,
    /// Updated `status.checks`, or `None` if no new outcome is known.
    checks: Option<Vec<CheckStatus>>,
    /// When a probe that hasn't started yet exceeds its deadline.
    recheck_after: Option<Duration>,
}

/// Record the outcome of the latest probe run in a PolicyReport.
async fn process_probe_jobs(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
) -> Result<ProbeOutcome, ReconcileError> {
    let client = &ctx.kube_client;
    let observability = &ctx.observability;
    let name = na.name_any();
    let jobs_api: Api<Job> = Api::namespaced(client.clone(), namespace);
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);

    let job_selector =
        format!("app.kubernetes.io/name=netchecks,app.kubernetes.io/instance={name}");
    let jobs = jobs_api
        .list(&ListParams::default().labels(&job_selector))
        .await?
        .items;
    let jobs = newest_first(jobs);
    let list_pods = |selector: String| {
        let pods_api = pods_api.clone();
        async move {
            let params = ListParams::default().labels(&selector);
            Ok(pods_api.list(&params).await?.items)
        }
    };

    let (latest_run, recheck_after) = find_latest_run(
        &jobs,
        ctx.config.probe_start_deadline,
        Utc::now(),
        &list_pods,
    )
    .await?;
    let waiting = |last_attempt| ProbeOutcome {
        state: ProbeState::Waiting { last_attempt },
        checks: None,
        recheck_after,
    };

    let job = match latest_run {
        Some(LatestRun::Finished(job)) => job,
        Some(LatestRun::NeverStarted {
            job,
            overdue_since,
            message,
        }) => {
            let results = failed_probe_results(
                &na.spec.rules,
                &message,
                Some(overdue_since.to_rfc3339_opts(SecondsFormat::Secs, true)),
            );
            let (state, checks) = report_probe_failure(
                ctx,
                na,
                namespace,
                job,
                &results,
                Execution::NeverStarted,
                message,
            )
            .await?;
            return Ok(ProbeOutcome {
                state,
                checks: Some(checks),
                recheck_after,
            });
        }
        None => {
            let retrying = jobs
                .iter()
                .find(|j| j.status.as_ref().and_then(|s| s.failed).unwrap_or(0) > 0);
            let last_attempt = match retrying {
                Some(job) => Some(describe_probe_failure(
                    job,
                    &list_pods(job_pod_selector(job)).await?,
                )),
                None => None,
            };
            return Ok(waiting(last_attempt));
        }
    };

    let pods = list_pods(job_pod_selector(job)).await?;

    if job_has_condition(job, "Failed") {
        let message = describe_probe_failure(job, &pods);
        let results = failed_probe_results(&na.spec.rules, &message, job_failed_at(job));
        let (state, checks) =
            report_probe_failure(ctx, na, namespace, job, &results, Execution::Ran, message)
                .await?;
        return Ok(ProbeOutcome {
            state,
            checks: Some(checks),
            recheck_after,
        });
    }

    let Some(pod) = latest_pod_in_phase(&pods, "Succeeded") else {
        return Ok(waiting(None));
    };

    let pod_name = pod.name_any();
    tracing::info!(name, namespace, pod = %pod_name, "processing completed probe pod");

    let log = pods_api.logs(&pod_name, &LogParams::default()).await?;

    if log.starts_with("unable to retrieve container logs") {
        tracing::warn!(pod = %pod_name, "unable to retrieve container logs");
        return Ok(waiting(None));
    }

    let probe_results: serde_json::Value = serde_json::from_str(&log).map_err(|err| {
        ReconcileError::ResultParse(format!("failed to parse probe output as JSON: {err}"))
    })?;

    let summary = summarize_results(&probe_results);
    let report_resource = ctx.policy_report_resource().await?;
    upsert_policy_report(
        client,
        report_resource,
        &probe_results,
        na,
        namespace,
        &ctx.config,
        &summary,
    )
    .await?;

    let recorded = recorded_checks(na);
    record_probe_metrics(&probe_results, &name, recorded, observability);

    observability.record_policy_report_updated();
    Ok(ProbeOutcome {
        state: ProbeState::Completed { summary },
        checks: Some(update_checks(
            recorded,
            &na.spec.rules,
            &probe_results,
            Execution::Ran,
        )),
        recheck_after,
    })
}

/// The state of each rule as of the last reconcile.
fn recorded_checks(na: &NetworkAssertion) -> &[CheckStatus] {
    na.status.as_ref().map_or(&[], |status| &status.checks)
}

/// Report every rule as `error` because its probe has no results.
async fn report_probe_failure(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
    job: &Job,
    results: &serde_json::Value,
    execution: Execution,
    message: String,
) -> Result<(ProbeState, Vec<CheckStatus>), ReconcileError> {
    tracing::warn!(
        name = na.name_any(),
        namespace,
        job = %job.name_any(),
        message,
        "probe has no results"
    );

    let summary = summarize_results(results);
    let report_resource = ctx.policy_report_resource().await?;
    upsert_policy_report(
        &ctx.kube_client,
        report_resource,
        results,
        na,
        namespace,
        &ctx.config,
        &summary,
    )
    .await?;
    ctx.observability.record_policy_report_updated();

    let checks = update_checks(recorded_checks(na), &na.spec.rules, results, execution);
    let state = ProbeState::Failed {
        summary,
        message,
        execution,
    };
    Ok((state, checks))
}

/// Record probe timing metrics from the results.
///
/// The latest finished run is read again on every reconcile, so results that
/// `recorded` already covers are skipped to count each run once.
fn record_probe_metrics(
    probe_results: &serde_json::Value,
    assertion_name: &str,
    recorded: &[CheckStatus],
    observability: &crate::observability::OperatorObservability,
) {
    if let Some(assertions) = probe_results.get("assertions").and_then(|a| a.as_array()) {
        for assertion in assertions {
            let rule_name = assertion["name"].as_str().unwrap_or_default();
            if let Some(results) = assertion.get("results").and_then(|r| r.as_array()) {
                for result in results {
                    let probe_type = result
                        .get("spec")
                        .and_then(|s| s.get("type"))
                        .and_then(|t| t.as_str())
                        .unwrap_or("unknown");

                    let start = result_timestamp(result, "startTimestamp");
                    let end = result_timestamp(result, "endTimestamp");

                    if let (Some(start), Some(end)) = (start, end) {
                        if !is_new_run(recorded, rule_name, end) {
                            continue;
                        }
                        let duration = (end - start).num_milliseconds() as f64 / 1000.0;
                        observability.record_probe_duration(assertion_name, probe_type, duration);
                    }
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// PolicyReport
// ---------------------------------------------------------------------------

/// Create or update a PolicyReport from probe results.
///
/// `api_resource` is the PolicyReport resource discovered from the cluster
/// (see [`OperatorContext::policy_report_resource`]); the API version is not
/// hardcoded because the shared `wgpolicyk8s.io` CRDs are distributed by
/// several projects that serve different version sets.
async fn upsert_policy_report(
    client: &Client,
    api_resource: &ApiResource,
    probe_results: &serde_json::Value,
    na: &NetworkAssertion,
    namespace: &str,
    config: &OperatorConfig,
    report_summary: &serde_json::Value,
) -> Result<(), ReconcileError> {
    let assertion_name = na.name_any();

    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    let mut report_results = convert_results_for_policy_report(probe_results);

    // Truncate results if necessary
    if report_results.len() > config.policy_report_max_results {
        let start = report_results.len() - config.policy_report_max_results;
        report_results = report_results.split_off(start);
    }

    let mut labels = common_labels(&assertion_name);
    labels.insert(
        "policy.kubernetes.io/engine".to_string(),
        "netcheck".to_string(),
    );

    let annotations = BTreeMap::from([
        ("category".to_string(), "Network".to_string()),
        ("created-by".to_string(), "netcheck".to_string()),
        (
            "netcheck-operator-version".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ]);

    let api: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, api_resource);

    let report_data = serde_json::json!({
        "results": report_results,
        "summary": report_summary,
    });

    let mut obj = DynamicObject::new(&assertion_name, api_resource);
    obj.metadata = ObjectMeta {
        name: Some(assertion_name.clone()),
        namespace: Some(namespace.to_string()),
        labels: Some(labels),
        annotations: Some(annotations),
        owner_references: Some(vec![owner_ref]),
        ..Default::default()
    };
    obj.data = report_data;

    // Try server-side apply first; fall back to create-or-replace
    match api
        .patch(
            &assertion_name,
            &PatchParams::apply("netchecks-operator").force(),
            &Patch::Apply(&obj),
        )
        .await
    {
        Ok(_) => {
            tracing::info!(
                assertion = %assertion_name,
                api_version = %api_resource.api_version,
                "upserted PolicyReport"
            );
        }
        Err(kube::Error::Api(err)) if err.code == 422 || err.code == 500 => {
            // Server-side apply may fail with 422 (field conflicts) or 500
            // (schema validation on CRDs like PolicyReport). Fall back to
            // get-then-create-or-replace.
            tracing::warn!(
                assertion = %assertion_name,
                code = err.code,
                "server-side apply failed, falling back to create/replace"
            );
            match api.get(&assertion_name).await {
                Ok(existing) => {
                    obj.metadata.resource_version = existing.metadata.resource_version.clone();
                    api.replace(&assertion_name, &PostParams::default(), &obj)
                        .await?;
                }
                Err(kube::Error::Api(err)) if err.code == 404 => {
                    api.create(&PostParams::default(), &obj).await?;
                }
                Err(err) => return Err(err.into()),
            }
        }
        Err(err) => return Err(err.into()),
    }

    Ok(())
}

/// Summarize probe results into pass/fail/warn/error/skip counts.
fn summarize_results(probe_results: &serde_json::Value) -> serde_json::Value {
    let mut pass: i64 = 0;
    let mut fail: i64 = 0;
    let mut warn: i64 = 0;
    let mut error: i64 = 0;
    let mut skip: i64 = 0;

    if let Some(assertions) = probe_results.get("assertions").and_then(|a| a.as_array()) {
        for assertion in assertions {
            if let Some(results) = assertion.get("results").and_then(|r| r.as_array()) {
                for result in results {
                    match result
                        .get("status")
                        .and_then(|s| s.as_str())
                        .unwrap_or("skip")
                    {
                        "pass" => pass += 1,
                        "fail" => fail += 1,
                        "warn" => warn += 1,
                        "error" => error += 1,
                        _ => skip += 1,
                    }
                }
            }
        }
    }

    // Only include non-zero counts (matches PolicyReport convention and
    // existing integration test expectations).
    let mut summary = serde_json::Map::new();
    if pass > 0 {
        summary.insert("pass".to_string(), serde_json::json!(pass));
    }
    if fail > 0 {
        summary.insert("fail".to_string(), serde_json::json!(fail));
    }
    if warn > 0 {
        summary.insert("warn".to_string(), serde_json::json!(warn));
    }
    if error > 0 {
        summary.insert("error".to_string(), serde_json::json!(error));
    }
    if skip > 0 {
        summary.insert("skip".to_string(), serde_json::json!(skip));
    }
    serde_json::Value::Object(summary)
}

/// Convert probe results to PolicyReport result entries.
fn convert_results_for_policy_report(probe_results: &serde_json::Value) -> Vec<serde_json::Value> {
    let mut results = Vec::new();

    let Some(assertions) = probe_results.get("assertions").and_then(|a| a.as_array()) else {
        return results;
    };

    for assertion in assertions {
        let assertion_name = assertion
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("unknown");

        let Some(test_results) = assertion.get("results").and_then(|r| r.as_array()) else {
            continue;
        };

        for (i, test_result) in test_results.iter().enumerate() {
            let rule_name = test_result
                .get("name")
                .and_then(|n| n.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("{assertion_name}-rule-{}", i + 1));

            let category = test_result
                .get("spec")
                .and_then(|s| s.get("type"))
                .and_then(|t| t.as_str())
                .unwrap_or("unknown");

            let status = test_result
                .get("status")
                .and_then(|s| s.as_str())
                .unwrap_or("skip");

            let message = test_result
                .get("message")
                .and_then(|m| m.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| format!("Rule from {assertion_name}"));

            let timestamp = test_result
                .get("data")
                .and_then(|d| d.get("endTimestamp"))
                .and_then(|t| t.as_str())
                .map(convert_iso_timestamp);

            let properties = serde_json::json!({
                "spec": test_result.get("spec").map(|v| v.to_string()).unwrap_or_default(),
                "data": test_result.get("data").map(|v| v.to_string()).unwrap_or_default(),
            });

            let mut result = serde_json::json!({
                "source": "netchecks",
                "policy": assertion_name,
                "rule": rule_name,
                "category": category,
                "result": status,
                "message": message,
                "properties": properties,
            });

            if let Some(ts) = timestamp {
                result
                    .as_object_mut()
                    .unwrap()
                    .insert("timestamp".to_string(), ts);
            }

            results.push(result);
        }
    }

    results
}

/// Convert an ISO 8601 timestamp string to Kubernetes meta/v1.Timestamp format.
fn convert_iso_timestamp(iso: &str) -> serde_json::Value {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(iso) {
        serde_json::json!({
            "nanos": 0,
            "seconds": dt.timestamp(),
        })
    } else if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(iso, "%Y-%m-%dT%H:%M:%S%.f") {
        serde_json::json!({
            "nanos": 0,
            "seconds": dt.and_utc().timestamp(),
        })
    } else {
        serde_json::json!({
            "nanos": 0,
            "seconds": 0,
        })
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crd::NetworkAssertionSpec;

    /// Create a test NetworkAssertion with realistic metadata (including UID).
    fn test_network_assertion(name: &str, rules: Vec<Rule>) -> NetworkAssertion {
        NetworkAssertion {
            metadata: ObjectMeta {
                name: Some(name.to_string()),
                namespace: Some("default".to_string()),
                uid: Some("test-uid-12345".to_string()),
                generation: Some(1),
                ..Default::default()
            },
            spec: NetworkAssertionSpec {
                rules,
                schedule: None,
                context: vec![],
                template: None,
                disable_redaction: false,
            },
            status: None,
        }
    }

    fn test_config() -> OperatorConfig {
        OperatorConfig {
            probe_image_repository: "ghcr.io/hardbyte/netchecks".to_string(),
            probe_image_tag: "test".to_string(),
            probe_image_pull_policy: "IfNotPresent".to_string(),
            probe_resources: None,
            policy_report_max_results: 100,
            probe_start_deadline: Duration::from_secs(300),
        }
    }

    fn simple_http_rule() -> Rule {
        Rule {
            name: "http-check".to_string(),
            fields: BTreeMap::from([
                ("type".to_string(), serde_json::json!("http")),
                ("url".to_string(), serde_json::json!("https://example.com")),
                ("expected".to_string(), serde_json::json!("pass")),
            ]),
        }
    }

    #[test]
    fn build_job_creates_valid_job_with_owner_ref() {
        let na = test_network_assertion("my-job", vec![simple_http_rule()]);
        let config = test_config();
        let job = build_job(&na, &config).expect("should build job");

        assert_eq!(job.metadata.name.as_deref(), Some("my-job"));
        assert_eq!(job.metadata.namespace.as_deref(), Some("default"));

        let owner_refs = job.metadata.owner_references.as_ref().unwrap();
        assert_eq!(owner_refs.len(), 1);
        assert_eq!(owner_refs[0].name, "my-job");

        let annotations = job.metadata.annotations.as_ref().unwrap();
        assert_eq!(annotations["netchecks.io/spec-generation"], "1");
    }

    #[test]
    fn build_cron_job_creates_valid_cronjob() {
        let na = test_network_assertion("scheduled", vec![simple_http_rule()]);
        let config = test_config();
        let cron = build_cron_job(&na, &config, "*/5 * * * *").expect("should build cronjob");

        assert_eq!(cron.metadata.name.as_deref(), Some("scheduled"));
        let spec = &cron.spec;
        assert_eq!(spec.schedule, "*/5 * * * *");
        assert!(spec.job_template.spec.is_some());
    }

    #[test]
    fn build_job_spec_mounts_config_volume() {
        let na = test_network_assertion("test", vec![simple_http_rule()]);
        let config = test_config();
        let job_spec = build_job_spec(&na, &config);

        let volumes = job_spec
            .template
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap();
        assert!(volumes.iter().any(|v| v.name == "netcheck-rules"));

        let container = &job_spec.template.spec.as_ref().unwrap().containers[0];
        assert_eq!(container.name, "netcheck");
        assert_eq!(
            container.image.as_deref(),
            Some("ghcr.io/hardbyte/netchecks:test")
        );

        let mounts = container.volume_mounts.as_ref().unwrap();
        assert!(mounts
            .iter()
            .any(|m| m.name == "netcheck-rules" && m.mount_path == "/netcheck"));
    }

    #[test]
    fn build_job_spec_with_context_volumes() {
        let mut na = test_network_assertion("ctx-test", vec![simple_http_rule()]);
        na.spec.context = vec![
            ContextSpec {
                name: "my-cm".to_string(),
                config_map: Some(serde_json::json!({"name": "source-cm", "optional": true})),
                secret: None,
                inline: None,
            },
            ContextSpec {
                name: "my-secret".to_string(),
                config_map: None,
                secret: Some(serde_json::json!({"name": "source-secret"})),
                inline: None,
            },
            ContextSpec {
                name: "my-inline".to_string(),
                config_map: None,
                secret: None,
                inline: Some(serde_json::json!({"key": "val"})),
            },
        ];
        let config = test_config();
        let job_spec = build_job_spec(&na, &config);

        let volumes = job_spec
            .template
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap();
        // netcheck-rules + my-cm + my-secret = 3 (inline doesn't get a volume)
        assert_eq!(volumes.len(), 3);
        assert!(volumes.iter().any(|v| v.name == "my-cm"));
        assert!(volumes.iter().any(|v| v.name == "my-secret"));

        // Check optional flag was preserved on ConfigMap volume
        let cm_vol = volumes.iter().find(|v| v.name == "my-cm").unwrap();
        assert_eq!(cm_vol.config_map.as_ref().unwrap().optional, Some(true));

        let mounts = job_spec.template.spec.as_ref().unwrap().containers[0]
            .volume_mounts
            .as_ref()
            .unwrap();
        assert!(mounts.iter().any(|m| m.mount_path == "/mnt/my-cm"));
        assert!(mounts.iter().any(|m| m.mount_path == "/mnt/my-secret"));
    }

    #[test]
    fn build_job_spec_disable_redaction_flag() {
        let mut na = test_network_assertion("redact-test", vec![simple_http_rule()]);
        na.spec.disable_redaction = true;
        let config = test_config();
        let job_spec = build_job_spec(&na, &config);

        let command = job_spec.template.spec.as_ref().unwrap().containers[0]
            .command
            .as_ref()
            .unwrap();
        assert!(command.contains(&"--disable-redaction".to_string()));
    }

    #[test]
    fn build_job_spec_applies_probe_resources() {
        let na = test_network_assertion("res-test", vec![simple_http_rule()]);
        let mut config = test_config();
        config.probe_resources = Some(
            serde_json::from_str(
                r#"{"requests":{"cpu":"20m","memory":"64Mi"},"limits":{"cpu":"100m","memory":"128Mi"}}"#,
            )
            .unwrap(),
        );
        let job_spec = build_job_spec(&na, &config);

        let container = &job_spec.template.spec.as_ref().unwrap().containers[0];
        let resources = container.resources.as_ref().expect("resources set");
        assert_eq!(
            resources
                .requests
                .as_ref()
                .and_then(|m| m.get("cpu"))
                .map(|q| q.0.as_str()),
            Some("20m")
        );
        assert_eq!(
            resources
                .limits
                .as_ref()
                .and_then(|m| m.get("memory"))
                .map(|q| q.0.as_str()),
            Some("128Mi")
        );
    }

    #[test]
    fn build_job_spec_no_resources_when_unset() {
        let na = test_network_assertion("res-test", vec![simple_http_rule()]);
        let config = test_config();
        let job_spec = build_job_spec(&na, &config);

        let container = &job_spec.template.spec.as_ref().unwrap().containers[0];
        assert!(container.resources.is_none());
    }

    #[test]
    fn scheduled_and_one_off_probes_use_runtime_class() {
        let mut na = test_network_assertion("sandboxed", vec![simple_http_rule()]);
        na.spec.template = Some(serde_json::json!({
            "spec": {"runtimeClassName": "gvisor"}
        }));

        let job = build_job(&na, &test_config()).unwrap();
        let job_pod_spec = job.spec.unwrap().template.spec.unwrap();
        assert_eq!(job_pod_spec.runtime_class_name.as_deref(), Some("gvisor"));

        let cron_job = build_cron_job(&na, &test_config(), "@hourly").unwrap();
        let cron_job_spec = cron_job.spec.job_template.spec.unwrap();
        let cron_pod_spec = cron_job_spec.template.spec.unwrap();
        assert_eq!(cron_pod_spec.runtime_class_name.as_deref(), Some("gvisor"));
    }

    #[test]
    fn template_overrides_node_selector() {
        let mut template = PodTemplateSpec {
            metadata: None,
            spec: Some(PodSpec {
                containers: vec![],
                ..Default::default()
            }),
        };

        let overrides = serde_json::json!({
            "spec": {
                "nodeSelector": {"disktype": "ssd", "region": "us-east"}
            }
        });

        apply_template_overrides(&mut template, &overrides);
        let node_selector = template
            .spec
            .as_ref()
            .unwrap()
            .node_selector
            .as_ref()
            .unwrap();
        assert_eq!(node_selector["disktype"], "ssd");
        assert_eq!(node_selector["region"], "us-east");
    }

    #[test]
    fn summarize_results_empty_assertions() {
        let probe_results = serde_json::json!({"assertions": []});
        let summary = summarize_results(&probe_results);
        assert!(summary.as_object().unwrap().is_empty());
    }

    #[test]
    fn summarize_results_missing_assertions_key() {
        let probe_results = serde_json::json!({});
        let summary = summarize_results(&probe_results);
        assert!(summary.as_object().unwrap().is_empty());
    }

    #[test]
    fn convert_results_multiple_assertions() {
        let probe_results = serde_json::json!({
            "assertions": [
                {"name": "a1", "results": [{"status": "pass", "spec": {"type": "http"}, "data": {}}]},
                {"name": "a2", "results": [
                    {"status": "fail", "spec": {"type": "dns"}, "data": {}},
                    {"status": "pass", "spec": {"type": "dns"}, "data": {}}
                ]}
            ]
        });
        let results = convert_results_for_policy_report(&probe_results);
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["policy"], "a1");
        assert_eq!(results[1]["policy"], "a2");
        assert_eq!(results[2]["policy"], "a2");
    }

    #[test]
    fn transform_rule_preserves_fields() {
        let rule = Rule {
            name: "test".to_string(),
            fields: BTreeMap::from([
                ("type".to_string(), serde_json::json!("http")),
                ("url".to_string(), serde_json::json!("https://example.com")),
                ("expected".to_string(), serde_json::json!("pass")),
            ]),
        };

        let transformed = transform_rule_for_config(&rule);
        assert_eq!(transformed["name"], "test");
        assert_eq!(transformed["type"], "http");
        assert_eq!(transformed["url"], "https://example.com");
    }

    #[test]
    fn transform_rule_moves_validate_pattern_to_validation() {
        let rule = Rule {
            name: "test".to_string(),
            fields: BTreeMap::from([
                ("type".to_string(), serde_json::json!("http")),
                (
                    "validate".to_string(),
                    serde_json::json!({
                        "message": "Should work",
                        "pattern": {"status": "pass"}
                    }),
                ),
            ]),
        };

        let transformed = transform_rule_for_config(&rule);
        assert_eq!(transformed["validation"]["status"], "pass");
        assert!(transformed["validate"]
            .as_object()
            .unwrap()
            .get("pattern")
            .is_none());
        assert_eq!(transformed["validate"]["message"], "Should work");
    }

    #[test]
    fn transform_context_configmap() {
        let ctx = ContextSpec {
            name: "my-config".to_string(),
            config_map: Some(serde_json::json!({"name": "cm-name"})),
            secret: None,
            inline: None,
        };

        let transformed = transform_context_for_config(&ctx);
        assert_eq!(transformed["name"], "my-config");
        assert_eq!(transformed["type"], "directory");
        assert_eq!(transformed["path"], "/mnt/my-config");
    }

    #[test]
    fn transform_context_secret() {
        let ctx = ContextSpec {
            name: "my-secret".to_string(),
            config_map: None,
            secret: Some(serde_json::json!({"name": "secret-name"})),
            inline: None,
        };

        let transformed = transform_context_for_config(&ctx);
        assert_eq!(transformed["type"], "directory");
        assert_eq!(transformed["path"], "/mnt/my-secret");
    }

    #[test]
    fn transform_context_inline() {
        let ctx = ContextSpec {
            name: "inline-data".to_string(),
            config_map: None,
            secret: None,
            inline: Some(serde_json::json!({"key": "value"})),
        };

        let transformed = transform_context_for_config(&ctx);
        assert_eq!(transformed["type"], "inline");
        assert_eq!(transformed["data"]["key"], "value");
    }

    #[test]
    fn build_cli_config_structure() {
        let rules = vec![Rule {
            name: "test-rule".to_string(),
            fields: BTreeMap::from([
                ("type".to_string(), serde_json::json!("http")),
                ("url".to_string(), serde_json::json!("https://example.com")),
            ]),
        }];
        let contexts = vec![ContextSpec {
            name: "ctx".to_string(),
            config_map: Some(serde_json::json!({"name": "cm"})),
            secret: None,
            inline: None,
        }];

        let config = build_cli_config(&rules, &contexts);
        assert!(config.get("assertions").is_some());
        assert!(config.get("contexts").is_some());
        assert_eq!(config["assertions"].as_array().unwrap().len(), 1);
        assert_eq!(config["contexts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn summarize_results_counts_correctly() {
        let probe_results = serde_json::json!({
            "assertions": [
                {
                    "name": "test",
                    "results": [
                        {"status": "pass"},
                        {"status": "pass"},
                        {"status": "fail"},
                        {"status": "warn"},
                    ]
                }
            ]
        });

        let summary = summarize_results(&probe_results);
        assert_eq!(summary["pass"], 2);
        assert_eq!(summary["fail"], 1);
        assert_eq!(summary["warn"], 1);
        assert!(summary.get("error").is_none());
        assert!(summary.get("skip").is_none());
    }

    #[test]
    fn summarize_results_unknown_status_counted_as_skip() {
        let probe_results = serde_json::json!({
            "assertions": [{"name": "t", "results": [{"status": "unknown"}]}]
        });
        let summary = summarize_results(&probe_results);
        assert_eq!(summary["skip"], 1);
    }

    #[test]
    fn summarize_results_missing_status_counted_as_skip() {
        let probe_results = serde_json::json!({
            "assertions": [{"name": "t", "results": [{}]}]
        });
        let summary = summarize_results(&probe_results);
        assert_eq!(summary["skip"], 1);
    }

    #[test]
    fn convert_results_creates_policy_report_entries() {
        let probe_results = serde_json::json!({
            "assertions": [
                {
                    "name": "http-test",
                    "results": [
                        {
                            "name": "rule-1",
                            "status": "pass",
                            "message": "HTTP check passed",
                            "spec": {"type": "http", "url": "https://example.com"},
                            "data": {
                                "startTimestamp": "2024-01-01T00:00:00+00:00",
                                "endTimestamp": "2024-01-01T00:00:01+00:00"
                            }
                        }
                    ]
                }
            ]
        });

        let results = convert_results_for_policy_report(&probe_results);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["source"], "netchecks");
        assert_eq!(results[0]["policy"], "http-test");
        assert_eq!(results[0]["rule"], "rule-1");
        assert_eq!(results[0]["category"], "http");
        assert_eq!(results[0]["result"], "pass");
        assert!(results[0]["timestamp"].is_object());
    }

    #[test]
    fn convert_results_generates_rule_name_when_missing() {
        let probe_results = serde_json::json!({
            "assertions": [
                {"name": "test", "results": [{"status": "pass", "spec": {"type": "http"}, "data": {}}]}
            ]
        });

        let results = convert_results_for_policy_report(&probe_results);
        assert_eq!(results[0]["rule"], "test-rule-1");
    }

    #[test]
    fn convert_iso_timestamp_rfc3339() {
        let ts = convert_iso_timestamp("2024-01-01T00:00:00+00:00");
        assert_eq!(ts["seconds"], 1704067200);
        assert_eq!(ts["nanos"], 0);
    }

    #[test]
    fn convert_iso_timestamp_naive() {
        let ts = convert_iso_timestamp("2024-01-01T00:00:00.000");
        assert_eq!(ts["nanos"], 0);
        // Exact seconds depend on UTC interpretation
        assert!(ts["seconds"].as_i64().unwrap() > 0);
    }

    #[test]
    fn convert_iso_timestamp_invalid_returns_zero() {
        let ts = convert_iso_timestamp("not-a-timestamp");
        assert_eq!(ts["seconds"], 0);
    }

    #[test]
    fn template_overrides_merge_labels() {
        let mut template = PodTemplateSpec {
            metadata: Some(ObjectMeta {
                labels: Some(BTreeMap::from([(
                    "existing".to_string(),
                    "label".to_string(),
                )])),
                ..Default::default()
            }),
            spec: Some(PodSpec {
                containers: vec![],
                ..Default::default()
            }),
        };

        let overrides = serde_json::json!({
            "metadata": {
                "labels": {"new-label": "value"},
                "annotations": {"my": "annotation"}
            }
        });

        apply_template_overrides(&mut template, &overrides);

        let labels = template.metadata.as_ref().unwrap().labels.as_ref().unwrap();
        assert_eq!(labels["existing"], "label");
        assert_eq!(labels["new-label"], "value");

        let annotations = template
            .metadata
            .as_ref()
            .unwrap()
            .annotations
            .as_ref()
            .unwrap();
        assert_eq!(annotations["my"], "annotation");
    }

    #[test]
    fn template_overrides_service_account() {
        let mut template = PodTemplateSpec {
            metadata: None,
            spec: Some(PodSpec {
                containers: vec![],
                ..Default::default()
            }),
        };

        let overrides = serde_json::json!({
            "spec": {"serviceAccountName": "my-sa"}
        });

        apply_template_overrides(&mut template, &overrides);
        assert_eq!(
            template.spec.as_ref().unwrap().service_account_name,
            Some("my-sa".to_string())
        );
    }

    #[test]
    fn build_condition_sets_all_fields() {
        let condition = build_condition("True", "ProbeComplete", "3 pass, 1 fail");

        assert_eq!(condition.condition_type, "Reconciled");
        assert_eq!(condition.status, "True");
        assert_eq!(condition.reason, "ProbeComplete");
        assert_eq!(condition.message, "3 pass, 1 fail");
        // Timestamp should be a valid RFC 3339 string
        assert!(chrono::DateTime::parse_from_rfc3339(&condition.last_transition_time).is_ok());
    }

    #[test]
    fn format_summary_message_with_results() {
        let summary = serde_json::json!({"pass": 5, "fail": 2});
        assert_eq!(format_summary_message(&summary), "5 pass, 2 fail");
    }

    #[test]
    fn format_summary_message_all_pass() {
        let summary = serde_json::json!({"pass": 3});
        assert_eq!(format_summary_message(&summary), "3 pass");
    }

    #[test]
    fn format_summary_message_mixed() {
        let summary = serde_json::json!({"pass": 1, "fail": 1, "warn": 2, "skip": 1});
        assert_eq!(
            format_summary_message(&summary),
            "1 pass, 1 fail, 2 warn, 1 skip"
        );
    }

    #[test]
    fn format_summary_message_empty() {
        let summary = serde_json::json!({});
        assert_eq!(format_summary_message(&summary), "No results yet");
    }

    #[test]
    fn format_summary_message_null() {
        let summary = serde_json::Value::Null;
        assert_eq!(format_summary_message(&summary), "No results yet");
    }

    fn finished_job(name: &str, created: &str, condition: &str) -> Job {
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": name, "creationTimestamp": created},
            "spec": {
                "selector": {"matchLabels": {"batch.kubernetes.io/controller-uid": name}},
                "template": {},
            },
            "status": {"conditions": [{
                "type": condition,
                "status": "True",
                "lastTransitionTime": "2026-01-01T00:10:00Z",
            }]},
        }))
        .unwrap()
    }

    fn failed_pod(name: &str, status: serde_json::Value) -> Pod {
        let mut status = status;
        status["phase"] = serde_json::json!("Failed");
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": name, "creationTimestamp": "2026-01-01T00:00:00Z"},
            "status": status,
        }))
        .unwrap()
    }

    fn unfinished_job(name: &str, created: &str) -> Job {
        let mut job = finished_job(name, created, "Complete");
        job.status =
            Some(serde_json::from_value(serde_json::json!({"startTime": created})).unwrap());
        job
    }

    fn pod_in_phase(phase: &str, created: &str, extra_status: serde_json::Value) -> Pod {
        let mut status = extra_status;
        status["phase"] = serde_json::json!(phase);
        serde_json::from_value(serde_json::json!({
            "metadata": {"name": "p", "creationTimestamp": created},
            "status": status,
        }))
        .unwrap()
    }

    fn waiting_container(reason: &str) -> serde_json::Value {
        serde_json::json!({"containerStatuses": [{
            "name": "netcheck", "image": "", "imageID": "", "ready": false, "restartCount": 0,
            "state": {"waiting": {"reason": reason}},
        }]})
    }

    /// Find the latest run at 01:00 with a start deadline of five minutes.
    /// Every unfinished Job has the given pods.
    async fn latest_run_at_one(jobs: Vec<Job>, pods: &[Pod]) -> (Option<String>, Option<Duration>) {
        let jobs = newest_first(jobs);
        let (run, recheck_after) = find_latest_run(
            &jobs,
            Duration::from_secs(300),
            "2026-01-01T01:00:00Z".parse().unwrap(),
            |_| async { Ok(pods.to_vec()) },
        )
        .await
        .unwrap();
        let run = run.map(|run| match run {
            LatestRun::Finished(job) => format!("finished {}", job.name_any()),
            LatestRun::NeverStarted {
                job,
                overdue_since,
                message,
            } => format!(
                "{} overdue since {}: {message}",
                job.name_any(),
                overdue_since.format("%H:%M")
            ),
        });
        (run, recheck_after)
    }

    #[tokio::test]
    async fn latest_run_is_the_newest_finished_job() {
        let old = "2026-01-01T00:00:00Z";
        let new = "2026-01-01T00:01:00Z";
        for (old_condition, new_condition) in [("Complete", "Failed"), ("Failed", "Complete")] {
            let jobs = vec![
                finished_job("old", old, old_condition),
                finished_job("new", new, new_condition),
            ];
            let (run, _) = latest_run_at_one(jobs, &[]).await;
            assert_eq!(run.unwrap(), "finished new");
        }
    }

    #[tokio::test]
    async fn latest_run_ignores_running_and_deleted_jobs() {
        let running = unfinished_job("running", "2026-01-01T00:02:00Z");
        let mut deleted = finished_job("deleted", "2026-01-01T00:01:00Z", "Complete");
        deleted.metadata.deletion_timestamp = deleted.metadata.creation_timestamp.clone();
        let pod = pod_in_phase("Running", "2026-01-01T00:02:00Z", serde_json::json!({}));
        assert_eq!(
            latest_run_at_one(vec![running, deleted], &[pod]).await,
            (None, None)
        );
    }

    #[tokio::test]
    async fn probe_that_cannot_start_supersedes_an_older_pass() {
        let passed = finished_job("passed", "2026-01-01T00:40:00Z", "Complete");
        let stuck = unfinished_job("stuck", "2026-01-01T00:50:00Z");
        let recent = unfinished_job("recent", "2026-01-01T00:58:00Z");

        // The newest run still has time to start, the one before it does not.
        let jobs = vec![passed.clone(), stuck, recent.clone()];
        let (run, recheck_after) = latest_run_at_one(jobs, &[]).await;
        assert_eq!(
            run.unwrap(),
            "stuck overdue since 00:55: Probe did not start within 300 seconds. \
             No pod could be created. See the events of job stuck."
        );
        assert_eq!(recheck_after, Some(Duration::from_secs(181)));

        let (run, recheck_after) = latest_run_at_one(vec![passed, recent], &[]).await;
        assert_eq!(run.unwrap(), "finished passed");
        assert_eq!(recheck_after, Some(Duration::from_secs(181)));
    }

    #[test]
    fn waiting_to_start_explains_the_cause() {
        let created = "2026-01-01T00:50:00Z";
        let job = unfinished_job("job", created);
        let cause = |status| {
            waiting_to_start(&job, &[pod_in_phase("Pending", created, status)]).map(|(_, c)| c)
        };
        assert_eq!(
            cause(waiting_container("ContainerCreating")).unwrap(),
            "Waiting on ContainerCreating. See the events of pod p."
        );
        let unschedulable = serde_json::json!({"conditions": [
            {"type": "PodScheduled", "status": "False", "reason": "Unschedulable"}
        ]});
        assert_eq!(
            cause(unschedulable).unwrap(),
            "Waiting on Unschedulable. See the events of pod p."
        );
    }

    #[test]
    fn retried_and_suspended_jobs_are_not_waiting_to_start() {
        let created = "2026-01-01T00:50:00Z";
        let mut job = unfinished_job("job", created);
        // Backing off after a crash
        assert!(waiting_to_start(&job, &[failed_pod("p", serde_json::json!({}))]).is_none());
        // The crashed pod has been removed
        job.status.as_mut().unwrap().failed = Some(1);
        assert!(waiting_to_start(&job, &[]).is_none());
        // Suspended, for example by a queueing controller
        job.status = Some(Default::default());
        assert!(waiting_to_start(&job, &[]).is_none());
    }

    #[test]
    fn status_for_probe_that_never_started_has_its_own_reason() {
        let state = ProbeState::Failed {
            summary: serde_json::json!({"error": 1}),
            message: "stuck".to_string(),
            execution: Execution::NeverStarted,
        };
        let (condition, _) = status_for_probe(&state);
        assert_eq!(condition.status, "False");
        assert_eq!(condition.reason, "ProbeNotStarted");
    }

    #[test]
    fn job_pod_selector_is_unique_to_the_job() {
        let job = finished_job("abc", "2026-01-01T00:00:00Z", "Complete");
        assert_eq!(
            job_pod_selector(&job),
            "batch.kubernetes.io/controller-uid=abc"
        );
    }

    #[test]
    fn describe_probe_failure_explains_the_cause() {
        let job = finished_job("job", "2026-01-01T00:00:00Z", "Failed");
        let terminated = |reason: &str, code: i32| {
            serde_json::json!({"containerStatuses": [{
                "name": "netcheck", "image": "", "imageID": "", "ready": false, "restartCount": 0,
                "state": {"terminated": {"reason": reason, "exitCode": code}},
            }]})
        };
        let describe = |status| describe_probe_failure(&job, &[failed_pod("p", status)]);

        assert_eq!(
            describe(terminated("Error", 1)),
            "Probe failed before reporting results (exit code 1). See the logs of pod p."
        );
        assert_eq!(
            describe(terminated("OOMKilled", 137)),
            "Probe failed before reporting results (OOMKilled, exit code 137). See the logs of pod p."
        );
        assert_eq!(
            describe(serde_json::json!({"reason": "Evicted"})),
            "Probe failed before reporting results (Evicted). See the logs of pod p."
        );
        assert_eq!(
            describe_probe_failure(&job, &[]),
            "Probe job job failed before reporting results."
        );
    }

    #[test]
    fn failed_probe_results_mark_every_rule_as_error() {
        let mut other = simple_http_rule();
        other.name = "other".to_string();
        let job = finished_job("job", "2026-01-01T00:00:00Z", "Failed");
        let results =
            failed_probe_results(&[simple_http_rule(), other], "crashed", job_failed_at(&job));

        assert_eq!(summarize_results(&results), serde_json::json!({"error": 2}));
        let report = convert_results_for_policy_report(&results);
        assert_eq!(report[0]["policy"], "http-check");
        assert_eq!(report[1]["policy"], "other");
        for entry in report {
            assert_eq!(entry["result"], "error");
            assert_eq!(entry["category"], "http");
            assert_eq!(entry["message"], "crashed");
            assert_eq!(entry["timestamp"]["seconds"], 1767226200);
        }
    }

    #[test]
    fn summary_merge_patch_clears_counts_from_earlier_runs() {
        assert_eq!(
            summary_merge_patch(&serde_json::json!({"error": 1})),
            serde_json::json!({
                "pass": null, "fail": null, "warn": null, "error": 1, "skip": null
            })
        );
    }

    #[test]
    fn status_for_failed_probe_is_not_ready() {
        let state = ProbeState::Failed {
            summary: serde_json::json!({"error": 1}),
            message: "crashed".to_string(),
            execution: Execution::Ran,
        };
        let (condition, summary) = status_for_probe(&state);
        assert_eq!(condition.status, "False");
        assert_eq!(condition.reason, "ProbeFailed");
        assert_eq!(condition.message, "crashed");
        assert_eq!(summary, Some(&serde_json::json!({"error": 1})));
    }

    #[test]
    fn status_for_waiting_probe_mentions_failed_attempt() {
        let state = ProbeState::Waiting {
            last_attempt: Some("Probe failed.".to_string()),
        };
        let (condition, summary) = status_for_probe(&state);
        assert_eq!(condition.status, "Unknown");
        assert_eq!(condition.reason, "Progressing");
        assert_eq!(condition.message, "Probe failed. Retrying.");
        assert_eq!(summary, None);
    }

    #[test]
    fn status_condition_serializes_correctly() {
        let condition = StatusCondition {
            condition_type: "Reconciled".to_string(),
            status: "True".to_string(),
            reason: "ProbeComplete".to_string(),
            message: "5 pass".to_string(),
            last_transition_time: "2024-01-01T00:00:00Z".to_string(),
        };

        let json = serde_json::to_value(&condition).unwrap();
        assert_eq!(json["type"], "Reconciled");
        assert_eq!(json["status"], "True");
        assert_eq!(json["reason"], "ProbeComplete");
        assert_eq!(json["message"], "5 pass");
        assert_eq!(json["lastTransitionTime"], "2024-01-01T00:00:00Z");
        // Ensure the field is named "type" not "condition_type"
        assert!(json.get("condition_type").is_none());
    }

    #[test]
    fn status_condition_deserializes_correctly() {
        let json = serde_json::json!({
            "type": "Reconciled",
            "status": "False",
            "reason": "InvalidSpec",
            "message": "rules must not be empty",
            "lastTransitionTime": "2024-01-01T00:00:00Z"
        });

        let condition: StatusCondition = serde_json::from_value(json).unwrap();
        assert_eq!(condition.condition_type, "Reconciled");
        assert_eq!(condition.status, "False");
        assert_eq!(condition.reason, "InvalidSpec");
    }
}
