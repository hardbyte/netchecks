//! Reconciliation logic for `NetworkAssertion` custom resources.
//!
//! Implements the core reconcile loop: validate spec, create ConfigMap with
//! rules, create Job/CronJob to run the probe, collect results from completed
//! pods, and upsert a PolicyReport.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use k8s_openapi::api::batch::v1::{
    CronJob, CronJobSpec, Job, JobCondition, JobSpec, JobTemplateSpec,
};
use k8s_openapi::api::core::v1::{
    ConfigMap, ConfigMapVolumeSource, Container, EnvVar, Pod, PodReadinessGate, PodSpec,
    PodTemplateSpec, SecretVolumeSource, Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DynamicObject, ListParams, LogParams, Patch, PatchParams, PostParams};
use kube::core::error_boundary::{DeserializeGuard, InvalidObject};
use kube::runtime::controller::Action;
use kube::{Client, Resource, ResourceExt};
use tracing::info;

use crate::checks::{self, duration_seconds, is_new_run};
use crate::context::{DiscoveryError, OperatorConfig, OperatorContext};
use crate::control::{
    accepted_earlier, allows_control_from, check_control, embedded_json, recheck_after,
    validate_controls, Control, NameResolution, Verdict, ALLOW_CONTROL_ANNOTATION,
    NAME_RESOLUTION_PROPERTY,
};
use crate::crd::{
    common_labels, CheckStatus, ContextSpec, NetworkAssertion, NetworkAssertionSpec, Rule,
    StatusCondition,
};
use crate::finished_pods::{is_job_label, reset_labels_of_finished_pods};
use crate::ownership::{
    create_owned, delete_owned, get_owned, is_controlled_by, jobs_controlled_by, pods_of_job,
    write_owned,
};
use crate::workload::{copy_network_identity, WorkloadKind, WorkloadRef};

/// Generation of the NetworkAssertion that a Job, or the PolicyReport made from
/// its results, was created for.
pub const SPEC_GENERATION_ANNOTATION: &str = "netchecks.io/spec-generation";

/// UID of the Job whose results a PolicyReport has. Empty if they aren't from a Job.
const JOB_UID_ANNOTATION: &str = "netchecks.io/job-uid";

/// Label with the assertion's name on probe pods and the Jobs of a CronJob.
///
/// The `app.kubernetes.io` labels of a pod can be overridden, since policies
/// often select on them, but this one can't.
pub const ASSERTION_LABEL: &str = "netchecks.io/assertion";

/// Readiness gate that keeps probe pods out of Service endpoints.
///
/// Probes are given the labels of the workload they stand in for, so that
/// workload's Services select them too. Nothing ever sets this condition, so
/// the pod never becomes Ready. Job completion only depends on the pod's phase.
const NEVER_READY_GATE: &str = "netchecks.io/accepts-traffic";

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

    #[error("the logs of probe pod {0} are not available")]
    LogsUnavailable(String),

    #[error("missing namespace on NetworkAssertion")]
    MissingNamespace,

    #[error(
        "a {kind} named \"{name}\" already exists and does not belong to this {owner}, so \
         nothing was changed. Rename the {owner}, or delete the {kind} if it isn't needed"
    )]
    NameConflict {
        kind: &'static str,
        name: String,
        owner: &'static str,
    },

    #[error("{kind:?} \"{name}\" from spec.workloadRef does not exist in this namespace")]
    WorkloadNotFound { kind: WorkloadKind, name: String },

    #[error("cannot stand in for the workload in spec.workloadRef: {0}")]
    UnsupportedWorkload(String),

    #[error("Kubernetes rejected the probe's {kind}: {message}")]
    ProbeRejected { kind: &'static str, message: String },

    #[error("Kubernetes rejected the PolicyReport with the results: {0}")]
    ReportRejected(String),

    #[error("cannot write PolicyReport: {0}")]
    PolicyReportDiscovery(#[from] DiscoveryError),
}

impl ReconcileError {
    /// Whether the assertion can't get results until something is changed, so
    /// that results of an earlier run must not be presented as current.
    ///
    /// Other errors are usually temporary and say nothing about the results.
    fn invalidates_results(&self) -> bool {
        matches!(
            self,
            Self::InvalidSpec(_)
                | Self::ResultParse(_)
                | Self::NameConflict { .. }
                | Self::WorkloadNotFound { .. }
                | Self::UnsupportedWorkload(_)
                | Self::ProbeRejected { .. }
                | Self::ReportRejected(_)
        )
    }

    /// Tell a Job or CronJob that the API server refuses apart from errors that
    /// say nothing about it, such as a timeout.
    ///
    /// Not everything in a spec is validated here, such as the cron schedule and
    /// the labels in `spec.template`. An admission policy or a quota can also refuse
    /// a valid one, mostly with 403 or 400. That may be lifted later, but until then
    /// nothing replaces the old results.
    fn or_probe_rejected(self, kind: &'static str) -> Self {
        match self {
            Self::Kube(kube::Error::Api(err)) if matches!(err.code, 400 | 403 | 422) => {
                Self::ProbeRejected {
                    kind,
                    message: err.message.clone(),
                }
            }
            other => other,
        }
    }

    /// Tell a PolicyReport that the API server will never accept, such as one that
    /// is too large, apart from errors that say nothing about it.
    fn or_report_rejected(self) -> Self {
        match self {
            // etcd's own limits are reported with code 500.
            Self::Kube(kube::Error::Api(err))
                if matches!(err.code, 400 | 413 | 422)
                    || err.message.contains("too large")
                    || err.message.contains("larger than max") =>
            {
                Self::ReportRejected(err.message.clone())
            }
            other => other,
        }
    }
}

/// Main reconcile entry point, called by the kube-rs controller.
///
/// Wraps the inner reconciliation logic so that status conditions are always
/// updated on the NetworkAssertion, regardless of success or failure.
///
/// The guard lets the watch continue if an object can't be deserialized. Without
/// it, one malformed object in any namespace would stop all of them from being
/// reconciled.
pub async fn reconcile(
    resource: Arc<DeserializeGuard<NetworkAssertion>>,
    ctx: Arc<OperatorContext>,
) -> Result<Action, ReconcileError> {
    let mut checks = None;
    let (resource, mut result) = match &resource.0 {
        Ok(resource) => {
            let resource = Arc::new(resource.clone());
            let result = reconcile_inner(resource.clone(), ctx.clone(), &mut checks).await;
            (resource, result)
        }
        Err(invalid) => {
            let guard = ctx.observability.start_reconcile();
            guard.record_result("error", "InvalidSpec");
            let error = ReconcileError::InvalidSpec(describe_invalid_object(invalid));
            (Arc::new(without_spec(invalid)), Err(error))
        }
    };

    if let Err(err) = &result {
        if err.invalidates_results() {
            if let Err(report_err) = report_error(&ctx, &resource, err).await {
                tracing::warn!(%report_err, "failed to update PolicyReport");
            }
        }
    }

    // This also applies if the assertion itself has a problem, since pods of
    // earlier runs can still exist. After other errors the results may not have been
    // recorded yet, and this can cause a pod to be deleted.
    let is_recorded = match &result {
        Ok(_) => true,
        Err(err) => err.invalidates_results(),
    };
    let reset = async {
        if is_recorded {
            reset_labels_of_finished_pods(&ctx.kube_client, &resource).await?;
        }
        Ok::<_, ReconcileError>(())
    };
    if let Err(err) = reset.await {
        tracing::warn!(%err, "failed to reset the labels of finished probe pods, will retry");
        if let Ok(outcome) = &mut result {
            outcome.action = Action::requeue(Duration::from_secs(30));
        }
    }

    // Update status conditions on the NetworkAssertion — best effort.
    let status_update = match &result {
        Ok(outcome) => update_status_success(&ctx.kube_client, &resource, outcome, checks).await,
        Err(err) => {
            let checks = checks_after_error(&resource, err, checks);
            update_status_error(&ctx.kube_client, &resource, err, checks).await
        }
    };
    if let Err(status_err) = status_update {
        tracing::warn!(%status_err, "failed to update NetworkAssertion status");
    }

    result.map(|outcome| outcome.action)
}

/// The metadata of an object that can't be deserialized, which is enough to report that.
fn without_spec(invalid: &InvalidObject) -> NetworkAssertion {
    NetworkAssertion {
        metadata: invalid.metadata.clone(),
        spec: NetworkAssertionSpec {
            rules: Vec::new(),
            workload_ref: None,
            schedule: None,
            context: Vec::new(),
            template: None,
            disable_redaction: false,
        },
        status: None,
    }
}

/// Say what is wrong with an object, without the values that serde quotes from it.
fn describe_invalid_object(invalid: &InvalidObject) -> String {
    let error = &invalid.error;
    let detail = match error.rsplit_once("Expected ") {
        Some((_, expected)) => format!("a field has the wrong type, expected {expected}"),
        None if error.starts_with("Missing field") => error.to_lowercase(),
        None => "a field has an unsupported value".to_string(),
    };
    format!("the NetworkAssertion can't be read: {detail}")
}

/// Outcome of a successful reconciliation, carrying data needed for status.
struct ReconcileOutcome {
    action: Action,
    job_name: String,
    probe: ProbeState,
}

/// What the probe Jobs of an assertion currently say about it.
#[derive(Debug, PartialEq)]
enum ProbeState {
    /// No run has finished yet. `last_attempt` describes the most recent
    /// failed attempt if the Job is being retried.
    Waiting { last_attempt: Option<String> },
    /// The latest finished run reported results.
    Completed {
        summary: serde_json::Value,
        /// When to look at the controls of the rules again, if that can still
        /// change a result.
        recheck_controls: Option<Duration>,
    },
    /// The latest finished run ended without reporting results.
    Failed {
        summary: serde_json::Value,
        message: String,
    },
}

/// Inner reconciliation logic.
///
/// Sets `checks` once the state of each rule is known, also if a later step fails.
async fn reconcile_inner(
    resource: Arc<NetworkAssertion>,
    ctx: Arc<OperatorContext>,
    checks: &mut Option<Vec<CheckStatus>>,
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

    if let Err(err) = validate_name(&resource)
        .and_then(|()| validate_controls(&resource).map_err(ReconcileError::InvalidSpec))
    {
        guard.record_result("error", "InvalidSpec");
        return Err(err);
    }

    let uid = resource
        .uid()
        .ok_or_else(|| ReconcileError::InvalidSpec("NetworkAssertion has no UID".into()))?;

    // Step 1: Build the probe and look up everything that shares the assertion's
    // name, so that an invalid spec or a name conflict is found before anything
    // is written.
    let existing_job = check_names(&ctx, &resource, &namespace, &uid).await?;
    // The Job of a one-time assertion is not replaced when the workload changes.
    let job_is_current = existing_job.as_ref().is_some_and(|job| {
        spec_generation(&job.metadata) == Some(current_generation(&resource).as_str())
    });
    let workload = match &resource.spec.workload_ref {
        Some(workload) if !job_is_current => {
            let workload = WorkloadRef::parse(workload)?;
            let template = workload.pod_template(&ctx.kube_client, &namespace).await;
            if let Err(
                ReconcileError::WorkloadNotFound { .. } | ReconcileError::UnsupportedWorkload(_),
            ) = &template
            {
                // The CronJob would keep testing a workload that is gone.
                delete_own_cronjob(&ctx.kube_client, &name, &namespace, &uid).await?;
            }
            Some(template?)
        }
        _ => None,
    };
    let probe_job_spec = build_job_spec(&resource, &ctx.config, workload.as_ref())?;

    // Step 2: Ensure ConfigMap with probe rules config. This precedes the Job and
    // CronJob, so a Job is never annotated with a newer generation than its rules.
    ensure_config_map(&ctx.kube_client, &resource, &namespace, &uid).await?;

    // Step 3: Ensure Job or CronJob
    let mut job_owners = vec![uid.clone()];
    if let Some(schedule) = &resource.spec.schedule {
        let cron_job = build_cron_job(&resource, probe_job_spec, schedule)?;
        let cron_job = ensure_cron_job(&ctx.kube_client, &namespace, &uid, cron_job)
            .await
            .map_err(|err| err.or_probe_rejected("CronJob"))?;
        job_owners.extend(cron_job.uid());
        let active = cron_job.status.and_then(|status| status.active);
        for job_name in active.into_iter().flatten().filter_map(|job| job.name) {
            let jobs: Api<Job> = Api::namespaced(ctx.kube_client.clone(), &namespace);
            if let Some(job) = jobs.get_opt(&job_name).await? {
                ensure_deadline(&jobs, job, &job_owners, &ctx.config).await?;
            }
        }
    } else {
        let job = build_job(&resource, probe_job_spec)?;
        ensure_job(&ctx.kube_client, &namespace, &job, existing_job.as_ref())
            .await
            .map_err(|err| err.or_probe_rejected("Job"))?;
        if let Some(job) = existing_job.filter(|_| job_is_current) {
            let jobs: Api<Job> = Api::namespaced(ctx.kube_client.clone(), &namespace);
            ensure_deadline(&jobs, job, &job_owners, &ctx.config).await?;
        }
        // Clean up any stale CronJob left from a previous scheduled config
        delete_own_cronjob(&ctx.kube_client, &name, &namespace, &uid).await?;
    }

    // Step 4: Process completed probe pods
    let probe =
        process_finished_jobs(&ctx, &resource, &namespace, &uid, &job_owners, checks).await?;

    guard.record_result("success", "Reconciled");

    // Determine requeue interval
    let action = if let ProbeState::Completed {
        recheck_controls: Some(delay),
        ..
    } = probe
    {
        Action::requeue(delay)
    } else if resource.spec.schedule.is_some() {
        // Scheduled assertion — changes to its CronJob and Jobs trigger reconciles;
        // this requeue is a safety net.
        Action::requeue(Duration::from_secs(300))
    } else if !matches!(probe, ProbeState::Waiting { .. }) {
        // One-time job finished and its outcome is recorded — slow requeue
        Action::requeue(Duration::from_secs(3600))
    } else {
        // One-time job still running — requeue to check again
        // (also triggered earlier by changes to the Job)
        Action::requeue(Duration::from_secs(60))
    };

    Ok(ReconcileOutcome {
        action,
        job_name: name,
        probe,
    })
}

/// Reject names that Kubernetes doesn't accept for the assertion's Job or CronJob.
///
/// A Job's name is a label value on its pods, and a CronJob appends a suffix to
/// its own name for each Job.
fn validate_name(na: &NetworkAssertion) -> Result<(), ReconcileError> {
    let (limit, what) = match na.spec.schedule {
        Some(_) => (52, "a scheduled NetworkAssertion"),
        None => (63, "a NetworkAssertion"),
    };
    let length = na.name_any().len();
    if length > limit {
        return Err(ReconcileError::InvalidSpec(format!(
            "the name of {what} can have at most {limit} characters, but this one has {length}"
        )));
    }
    Ok(())
}

/// Fail if anything else has the name of an object that the assertion needs.
///
/// Returns the Job of a one-time assertion if it already exists.
async fn check_names(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
    uid: &str,
) -> Result<Option<Job>, ReconcileError> {
    let client = &ctx.kube_client;
    let name = na.name_any();

    let config_maps: Api<ConfigMap> = Api::namespaced(client.clone(), namespace);
    get_owned(&config_maps, "ConfigMap", &name, uid).await?;

    let job = if na.spec.schedule.is_some() {
        let cron_jobs: Api<CronJob> = Api::namespaced(client.clone(), namespace);
        get_owned(&cron_jobs, "CronJob", &name, uid).await?;
        None
    } else {
        let jobs: Api<Job> = Api::namespaced(client.clone(), namespace);
        get_owned(&jobs, "Job", &name, uid).await?
    };

    // A missing PolicyReport API is reported when there are results to write.
    if let Ok(resource) = ctx.policy_report_resource().await {
        let reports: Api<DynamicObject> = Api::namespaced_with(client.clone(), namespace, resource);
        get_owned(&reports, "PolicyReport", &name, uid).await?;
    }
    Ok(job)
}

/// Error policy: determines requeue delay after reconciliation failure.
pub fn error_policy(
    _resource: Arc<DeserializeGuard<NetworkAssertion>>,
    error: &ReconcileError,
    _ctx: Arc<OperatorContext>,
) -> Action {
    tracing::error!(%error, "reconciliation failed");
    match error {
        ReconcileError::InvalidSpec(_) => Action::requeue(Duration::from_secs(300)),
        ReconcileError::ResultParse(_) => Action::requeue(Duration::from_secs(60)),
        // Often the objects of a deleted assertion with the same name, which
        // are garbage collected shortly after.
        ReconcileError::NameConflict { .. } => Action::requeue(Duration::from_secs(15)),
        // Often deployed at the same time as the assertion.
        ReconcileError::WorkloadNotFound { .. } => Action::requeue(Duration::from_secs(60)),
        ReconcileError::UnsupportedWorkload(_) => Action::requeue(Duration::from_secs(300)),
        // A policy or quota can change without an event for the assertion.
        ReconcileError::ProbeRejected { .. } => Action::requeue(Duration::from_secs(60)),
        ReconcileError::ReportRejected(_) => Action::requeue(Duration::from_secs(300)),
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
        ProbeState::Completed { summary, .. } => (
            build_condition("True", "ProbeComplete", &format_summary_message(summary)),
            Some(summary),
        ),
        ProbeState::Failed { summary, message } => (
            build_condition("False", "ProbeFailed", message),
            Some(summary),
        ),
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

/// Keep the transition time of a condition that hasn't changed.
///
/// Changing it on every reconcile would make each status update trigger the next
/// reconcile, for as long as a reconcile takes about a second or more.
fn keep_transition_time(mut condition: StatusCondition, na: &NetworkAssertion) -> StatusCondition {
    let previous = na
        .status
        .iter()
        .flat_map(|status| &status.conditions)
        .find(|previous| previous.condition_type == condition.condition_type);
    if let Some(previous) = previous.filter(|previous| {
        (&previous.status, &previous.reason) == (&condition.status, &condition.reason)
    }) {
        condition.last_transition_time = previous.last_transition_time.clone();
    }
    condition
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
    checks: Option<Vec<CheckStatus>>,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let namespace = na.namespace().ok_or(ReconcileError::MissingNamespace)?;
    let generation = na.metadata.generation;

    let (condition, summary) = status_for_probe(&outcome.probe);
    let condition = keep_transition_time(condition, na);

    let mut status_patch = serde_json::json!({
        "status": {
            "observedGeneration": generation,
            "jobName": outcome.job_name,
            "conditions": [condition],
            "summary": summary.map(summary_merge_patch),
        }
    });
    if let Some(checks) = checks {
        status_patch["status"]["checks"] = serde_json::to_value(checks)?;
    }

    let na_api: Api<DeserializeGuard<NetworkAssertion>> =
        Api::namespaced(client.clone(), &namespace);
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
    checks: Option<Vec<CheckStatus>>,
) -> Result<(), ReconcileError> {
    let name = na.name_any();
    let Some(namespace) = na.namespace() else {
        return Ok(()); // Can't update status without namespace
    };

    let reason = match error {
        ReconcileError::InvalidSpec(_) => "InvalidSpec",
        ReconcileError::ResultParse(_) => "ResultParseError",
        ReconcileError::NameConflict { .. } => "NameConflict",
        ReconcileError::WorkloadNotFound { .. } => "WorkloadNotFound",
        ReconcileError::UnsupportedWorkload(_) => "UnsupportedWorkload",
        ReconcileError::ProbeRejected { .. } => "ProbeRejected",
        ReconcileError::ReportRejected(_) => "ReportRejected",
        ReconcileError::PolicyReportDiscovery(_) => "PolicyReportApiUnavailable",
        _ => "ReconcileError",
    };

    let condition = build_condition("False", reason, &error.to_string());
    let condition = keep_transition_time(condition, na);

    let mut status_patch = serde_json::json!({
        "status": {
            "conditions": [condition],
            "summary": null,
        }
    });
    if let Some(checks) = checks {
        status_patch["status"]["checks"] = serde_json::to_value(checks)?;
    }

    let na_api: Api<DeserializeGuard<NetworkAssertion>> =
        Api::namespaced(client.clone(), &namespace);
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
    uid: &str,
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

    write_owned(&cm_api, "ConfigMap", uid, &config_map, |existing| {
        existing.data = config_map.data.clone();
    })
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
/// Moves `validate.pattern` to a top-level `validation` key if present, and
/// removes `control`, which the operator evaluates itself.
fn transform_rule_for_config(rule: &Rule) -> serde_json::Value {
    let mut value = serde_json::to_value(rule).expect("Rule serialization should not fail");
    if let Some(fields) = value.as_object_mut() {
        fields.remove("control");
    }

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
        // The probe keeps values from these out of its results.
        result["sensitive"] = serde_json::json!(context.secret.is_some());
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
    namespace: &str,
    job: &Job,
    existing: Option<&Job>,
) -> Result<(), ReconcileError> {
    let name = job.name_any();
    let jobs_api: Api<Job> = Api::namespaced(client.clone(), namespace);

    let Some(existing) = existing else {
        create_owned(&jobs_api, "Job", job).await?;
        tracing::info!(name, namespace, "created Job");
        return Ok(());
    };

    if spec_generation(&existing.metadata) == spec_generation(&job.metadata) {
        tracing::debug!(name, namespace, "Job already current");
        return Ok(());
    }

    tracing::info!(name, namespace, "spec changed, recreating Job");
    delete_owned(&jobs_api, existing).await?;
    match create_owned(&jobs_api, "Job", job).await {
        // A finalizer can keep the old Job around for a while. Its removal
        // triggers the reconcile that creates the new one.
        Err(ReconcileError::NameConflict { .. }) => {
            tracing::info!(
                name,
                namespace,
                "waiting for the previous Job to be deleted"
            );
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

/// Give an unfinished Job of an older version of the operator a deadline.
///
/// If its pod can't start, it would otherwise never end, and prevent every later run
/// of its CronJob. The deadline counts from the start of the Job.
async fn ensure_deadline(
    jobs: &Api<Job>,
    mut job: Job,
    owners: &[String],
    config: &OperatorConfig,
) -> Result<(), ReconcileError> {
    let is_own = owners
        .iter()
        .any(|uid| is_controlled_by(&job.metadata, uid));
    if !is_own || is_finished(&job) || job.metadata.deletion_timestamp.is_some() {
        return Ok(());
    }
    let Some(spec) = job
        .spec
        .as_mut()
        .filter(|spec| spec.active_deadline_seconds.is_none())
    else {
        return Ok(());
    };
    spec.active_deadline_seconds = Some(config.probe_pod.active_deadline_seconds.get().into());

    let name = job.name_any();
    match jobs.replace(&name, &PostParams::default(), &job).await {
        // It was changed in the meantime, which triggers another reconcile.
        Err(kube::Error::Api(err)) if matches!(err.code, 404 | 409) => Ok(()),
        result => {
            result?;
            tracing::info!(name, "set a deadline on an unfinished Job");
            Ok(())
        }
    }
}

/// Ensure a CronJob exists for this scheduled assertion.
async fn ensure_cron_job(
    client: &Client,
    namespace: &str,
    uid: &str,
    cron_job: CronJob,
) -> Result<CronJob, ReconcileError> {
    let cronjobs_api: Api<CronJob> = Api::namespaced(client.clone(), namespace);
    let desired = &cron_job.spec;
    let applied = write_owned(&cronjobs_api, "CronJob", uid, &cron_job, |existing| {
        existing.spec.schedule = desired.schedule.clone();
        existing.spec.concurrency_policy = desired.concurrency_policy.clone();
        existing.spec.job_template = desired.job_template.clone();
    })
    .await?;

    let (name, schedule) = (applied.name_any(), &applied.spec.schedule);
    tracing::info!(name, namespace, schedule, "ensured CronJob");
    Ok(applied)
}

/// Delete the assertion's CronJob, if it has one, when it should no longer run.
///
/// A CronJob that belongs to something else doesn't conflict with a one-time
/// assertion, so it is left alone.
async fn delete_own_cronjob(
    client: &Client,
    name: &str,
    namespace: &str,
    uid: &str,
) -> Result<(), ReconcileError> {
    let cronjobs_api: Api<CronJob> = Api::namespaced(client.clone(), namespace);

    match cronjobs_api.get_opt(name).await? {
        Some(cron_job) if is_controlled_by(&cron_job.metadata, uid) => {
            tracing::info!(name, namespace, "deleting CronJob");
            delete_owned(&cronjobs_api, &cron_job).await
        }
        _ => Ok(()),
    }
}

/// The spec generation an object was created for, if it was recorded.
fn spec_generation(metadata: &ObjectMeta) -> Option<&str> {
    metadata
        .annotations
        .as_ref()?
        .get(SPEC_GENERATION_ANNOTATION)
        .map(String::as_str)
}

/// Annotation recording the generation of the spec a probe Job is built from.
fn spec_generation_annotation(na: &NetworkAssertion) -> BTreeMap<String, String> {
    BTreeMap::from([(
        SPEC_GENERATION_ANNOTATION.to_string(),
        current_generation(na),
    )])
}

fn current_generation(na: &NetworkAssertion) -> String {
    na.metadata.generation.unwrap_or(0).to_string()
}

/// Build a one-time Job for a NetworkAssertion.
fn build_job(na: &NetworkAssertion, job_spec: JobSpec) -> Result<Job, ReconcileError> {
    let name = na.name_any();
    let labels = common_labels(&name);

    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: na.namespace(),
            labels: Some(labels),
            annotations: Some(spec_generation_annotation(na)),
            owner_references: Some(vec![owner_ref]),
            ..Default::default()
        },
        spec: Some(job_spec),
        ..Default::default()
    })
}

/// Build a CronJob for a scheduled NetworkAssertion.
fn build_cron_job(
    na: &NetworkAssertion,
    job_spec: JobSpec,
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
            // Runs that can't start or finish would otherwise pile up.
            concurrency_policy: Some("Forbid".to_string()),
            job_template: JobTemplateSpec {
                // Kubernetes would otherwise copy the pod's labels, which the
                // assertion's author can override, so the operator couldn't
                // rely on them to find its Jobs.
                metadata: Some(ObjectMeta {
                    labels: Some(probe_labels(&na.name_any())),
                    annotations: Some(spec_generation_annotation(na)),
                    ..Default::default()
                }),
                spec: Some(job_spec),
            },
            ..Default::default()
        },
        ..Default::default()
    })
}

/// Labels for probe pods, and for the Jobs a CronJob creates.
pub fn probe_labels(name: &str) -> BTreeMap<String, String> {
    probe_labels_for(ASSERTION_LABEL, name)
}

/// Labels for a probe of the resource that `label` has the name of.
pub fn probe_labels_for(label: &str, name: &str) -> BTreeMap<String, String> {
    let mut labels = common_labels(name);
    labels.insert(
        "app.kubernetes.io/component".to_string(),
        "probe".to_string(),
    );
    labels.insert(label.to_string(), name.to_string());
    labels
}

/// Build the JobSpec (shared between Job and CronJob).
///
/// `workload` is the pod template of the workload the probe stands in for. Its
/// settings replace the operator's, and `spec.template` replaces both.
fn build_job_spec(
    na: &NetworkAssertion,
    config: &OperatorConfig,
    workload: Option<&PodTemplateSpec>,
) -> Result<JobSpec, ReconcileError> {
    let name = na.name_any();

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

    let mut pod_template =
        probe_pod_template(config, probe_labels(&name), command, volumes, volume_mounts);

    if let Some(workload) = workload {
        copy_network_identity(workload, &mut pod_template);
    }

    // Apply template overrides from the NetworkAssertion spec
    if let Some(overrides) = &na.spec.template {
        apply_template_overrides(&mut pod_template, overrides)?;
    }
    protect_reserved_labels(&mut pod_template, ASSERTION_LABEL, &name);

    Ok(probe_job_spec(
        pod_template,
        config.probe_pod.active_deadline_seconds.get().into(),
    ))
}

/// The JobSpec that runs a probe pod.
pub fn probe_job_spec(pod_template: PodTemplateSpec, active_deadline_seconds: i64) -> JobSpec {
    JobSpec {
        template: pod_template,
        backoff_limit: Some(4),
        // A pod that can't be scheduled or started never fails by itself, and the
        // last result would stay in place forever.
        active_deadline_seconds: Some(active_deadline_seconds),
        ..Default::default()
    }
}

/// A probe pod with the operator's settings, before those of a workload are applied.
pub fn probe_pod_template(
    config: &OperatorConfig,
    labels: BTreeMap<String, String>,
    command: Vec<String>,
    volumes: Vec<Volume>,
    volume_mounts: Vec<VolumeMount>,
) -> PodTemplateSpec {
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
        security_context: Some(config.probe_pod.security_context.clone()),
        // Network plugins often start a pod before they have applied its network
        // policies, so a check made right away could reach a destination that is
        // blocked a moment later. They can also be slow to apply the rules that
        // allow access, so blocked checks are repeated. These are environment
        // variables because older probe images would reject unknown arguments.
        env: Some(vec![
            EnvVar {
                name: "NETCHECK_START_DELAY".to_string(),
                value: Some(config.probe_pod.start_delay_seconds.to_string()),
                ..Default::default()
            },
            EnvVar {
                name: "NETCHECK_RECHECK_DELAY".to_string(),
                value: Some(config.probe_pod.recheck_delay_seconds.to_string()),
                ..Default::default()
            },
        ]),
        ..Default::default()
    };

    PodTemplateSpec {
        metadata: Some(ObjectMeta {
            labels: Some(labels),
            annotations: non_empty(config.probe_pod.annotations.clone(), BTreeMap::is_empty),
            ..Default::default()
        }),
        spec: Some(PodSpec {
            restart_policy: Some("Never".to_string()),
            // The probe doesn't use the Kubernetes API. Cloud identities have a token
            // of their own.
            automount_service_account_token: Some(false),
            containers: vec![container],
            volumes: Some(volumes),
            readiness_gates: Some(vec![PodReadinessGate {
                condition_type: NEVER_READY_GATE.to_string(),
            }]),
            security_context: Some(config.probe_pod.pod_security_context.clone()),
            image_pull_secrets: non_empty(
                config.probe_pod.image_pull_secrets.clone(),
                Vec::is_empty,
            ),
            node_selector: non_empty(config.probe_pod.node_selector.clone(), BTreeMap::is_empty),
            tolerations: non_empty(config.probe_pod.tolerations.clone(), Vec::is_empty),
            affinity: config.probe_pod.affinity.clone(),
            ..Default::default()
        }),
    }
}

/// `None` for an empty collection, so that the field is left out of the pod.
fn non_empty<T>(value: T, is_empty: impl Fn(&T) -> bool) -> Option<T> {
    Some(value).filter(|value| !is_empty(value))
}

/// Undo overrides of the labels that identify a pod as part of its Job and of the
/// resource it probes for, whose name is the value of `label`.
///
/// Kubernetes sets its own labels on the pods of a Job to tell them apart. The
/// API server rejects a Job whose template has different values for them, which
/// for a CronJob would only show up as an event.
pub fn protect_reserved_labels(pod_template: &mut PodTemplateSpec, label: &str, name: &str) {
    let metadata = pod_template
        .metadata
        .get_or_insert_with(ObjectMeta::default);
    let labels = metadata.labels.get_or_insert_with(BTreeMap::new);
    labels.retain(|key, _| !is_job_label(key));
    labels.insert(label.to_string(), name.to_string());
}

/// Apply user-provided template overrides to the pod template.
///
/// Supports metadata labels/annotations and the spec fields serviceAccountName,
/// nodeSelector, tolerations, affinity and runtimeClassName. Anything else in the
/// template is ignored. In particular, assertion authors can't change the
/// security context or containers, or use the host's network.
fn apply_template_overrides(
    pod_template: &mut PodTemplateSpec,
    overrides: &serde_json::Value,
) -> Result<(), ReconcileError> {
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

            if let Some(tolerations) = template_field(spec_overrides, "tolerations")? {
                pod_spec.tolerations = Some(tolerations);
            }

            if let Some(affinity) = template_field(spec_overrides, "affinity")? {
                pod_spec.affinity = Some(affinity);
            }
        }
    }
    Ok(())
}

/// Parse a field of `spec.template.spec`, or `None` if it isn't set.
fn template_field<T: serde::de::DeserializeOwned>(
    template_spec: &serde_json::Value,
    field: &str,
) -> Result<Option<T>, ReconcileError> {
    template_spec
        .get(field)
        .filter(|value| !value.is_null())
        .map(|value| serde_json::from_value(value.clone()))
        .transpose()
        .map_err(|err| ReconcileError::InvalidSpec(format!("spec.template.spec.{field}: {err}")))
}

// ---------------------------------------------------------------------------
// Result processing
// ---------------------------------------------------------------------------

/// Whether a Job has the given condition type set to `True`.
pub fn job_has_condition(job: &Job, condition_type: &str) -> bool {
    job.status
        .as_ref()
        .and_then(|s| s.conditions.as_ref())
        .is_some_and(|conditions| {
            conditions
                .iter()
                .any(|c| c.type_ == condition_type && c.status == "True")
        })
}

/// Whether a Job has either completed or given up.
pub fn is_finished(job: &Job) -> bool {
    job_has_condition(job, "Complete") || job_has_condition(job, "Failed")
}

/// The most recently started Job that has either completed or given up.
///
/// A failed Job counts as a run: skipping it would leave the results of an
/// older successful run standing as if they were current.
fn latest_finished_job(jobs: &[Job]) -> Option<&Job> {
    jobs.iter()
        .filter(|j| j.metadata.deletion_timestamp.is_none())
        .filter(|j| is_finished(j))
        .max_by_key(|j| j.metadata.creation_timestamp.clone())
}

/// Whether a Job ran the assertion's current spec.
///
/// Older versions of the operator didn't record the generation on the Jobs of a
/// CronJob. Those are only accepted if the spec was never edited.
fn is_for_current_spec(job: &Job, na: &NetworkAssertion) -> bool {
    match spec_generation(&job.metadata) {
        Some(generation) => generation == current_generation(na),
        None => na.metadata.generation == Some(1),
    }
}

/// The newest pod in the given phase.
pub fn latest_pod_in_phase<'a>(pods: &'a [Pod], phase: &str) -> Option<&'a Pod> {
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
pub fn describe_probe_failure(job: &Job, pods: &[Pod]) -> String {
    // Kubernetes deletes a pod that is still active at the deadline.
    if failed_condition(job).is_some_and(|c| c.reason.as_deref() == Some("DeadlineExceeded")) {
        return format!(
            "Probe job {} didn't finish in time and was stopped. Its pod may have been unable to \
             start: look for events about the job and its pods.",
            job.name_any()
        );
    }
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

fn failed_condition(job: &Job) -> Option<&JobCondition> {
    job.status
        .as_ref()?
        .conditions
        .as_ref()?
        .iter()
        .find(|c| c.type_ == "Failed" && c.status == "True")
}

/// When the Job gave up, as an RFC 3339 string.
fn job_failed_at(job: &Job) -> Option<String> {
    failed_condition(job)?
        .last_transition_time
        .as_ref()
        .map(|t| t.0.to_string())
}

/// When the Job completed or gave up.
fn job_finished_at(job: &Job) -> Option<DateTime<Utc>> {
    let conditions = job.status.as_ref()?.conditions.as_ref()?;
    let finished = conditions
        .iter()
        .find(|c| matches!(c.type_.as_str(), "Complete" | "Failed") && c.status == "True")?;
    let time = finished.last_transition_time.as_ref()?;
    DateTime::from_timestamp(time.0.as_second(), 0)
}

/// When the probe of a failed Job crashed.
///
/// `None` if no pod shows that the probe ran. A node can reject or evict a pod
/// before its container starts, and pods stopped at the Job's deadline are gone.
fn probe_crashed_at(job: &Job, pods: &[Pod]) -> Option<DateTime<Utc>> {
    let has_run = pods
        .iter()
        .filter_map(|pod| pod.status.as_ref()?.container_statuses.as_ref())
        .flatten()
        .filter_map(|container| container.state.as_ref()?.terminated.as_ref())
        // The container runtime reports these if it couldn't start the command.
        .any(|t| {
            !matches!(
                t.reason.as_deref(),
                Some("StartError" | "ContainerCannotRun")
            )
        });
    job_finished_at(job).filter(|_| has_run)
}

/// The Jobs of an assertion.
///
/// `owners` are the UIDs of the assertion and of its CronJob, if it has one.
pub async fn list_probe_jobs(
    client: &Client,
    name: &str,
    namespace: &str,
    owners: &[String],
) -> Result<Vec<Job>, ReconcileError> {
    let jobs: Api<Job> = Api::namespaced(client.clone(), namespace);
    let selector = format!("app.kubernetes.io/name=netchecks,app.kubernetes.io/instance={name}");
    let jobs = jobs.list(&ListParams::default().labels(&selector)).await?;
    Ok(jobs_controlled_by(jobs.items, owners))
}

/// The state of each rule as of the last reconcile.
fn recorded_checks(na: &NetworkAssertion) -> &[CheckStatus] {
    na.status.as_ref().map_or(&[], |status| &status.checks)
}

/// The state of each rule to save after a reconcile failed, if it changes.
///
/// `checks` is the state that the reconcile found before it failed.
fn checks_after_error(
    na: &NetworkAssertion,
    error: &ReconcileError,
    checks: Option<Vec<CheckStatus>>,
) -> Option<Vec<CheckStatus>> {
    let recorded = recorded_checks(na);
    if matches!(error, ReconcileError::ReportRejected(_)) && checks.is_some() {
        // Only the report is missing. The run itself has results.
        return checks;
    }
    if error.invalidates_results() {
        return Some(checks::after_failure(recorded, &na.spec.rules, None));
    }
    let observed = na.status.as_ref().and_then(|s| s.observed_generation);
    if checks.is_none() && observed != na.metadata.generation {
        // The results are from an earlier spec.
        return Some(checks::without_results(recorded, &na.spec.rules));
    }
    checks
}

/// Record the outcome of the latest finished probe Job in a PolicyReport.
///
/// Sets `checks` to the new state of each rule before it writes the report, so
/// that a report that can't be written doesn't hide a failing check.
async fn process_finished_jobs(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
    uid: &str,
    job_owners: &[String],
    checks: &mut Option<Vec<CheckStatus>>,
) -> Result<ProbeState, ReconcileError> {
    let client = &ctx.kube_client;
    let observability = &ctx.observability;
    let name = na.name_any();
    let recorded = recorded_checks(na);
    let pods_api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let jobs = list_probe_jobs(client, &name, namespace, job_owners).await?;

    // Results of an earlier spec say nothing about the current one.
    let Some(job) = latest_finished_job(&jobs).filter(|job| is_for_current_spec(job, na)) else {
        let retrying = jobs
            .iter()
            .filter(|j| is_for_current_spec(j, na))
            .filter(|j| j.metadata.deletion_timestamp.is_none())
            .filter(|j| j.status.as_ref().and_then(|s| s.failed).unwrap_or(0) > 0)
            .max_by_key(|j| j.metadata.creation_timestamp.clone());
        let last_attempt = match retrying {
            Some(job) => {
                let pods = pods_api
                    .list(&ListParams::default().labels(&job_pod_selector(job)))
                    .await?;
                let pods = pods_of_job(pods.items, job);
                Some(describe_probe_failure(job, &pods))
            }
            None => None,
        };
        *checks = Some(checks::without_results(recorded, &na.spec.rules));
        return Ok(ProbeState::Waiting { last_attempt });
    };

    let pods = pods_api
        .list(&ListParams::default().labels(&job_pod_selector(job)))
        .await?
        .items;
    let pods = pods_of_job(pods, job);

    if job_has_condition(job, "Failed") {
        let message = describe_probe_failure(job, &pods);
        tracing::warn!(name, namespace, job = %job.name_any(), message, "probe job failed");

        let ran_at = probe_crashed_at(job, &pods);
        *checks = Some(checks::after_failure(recorded, &na.spec.rules, ran_at));
        let probe_results = failed_probe_results(&na.spec.rules, &message, job_failed_at(job));
        let summary =
            write_policy_report(ctx, na, namespace, uid, &probe_results, Some(job)).await?;
        observability.record_policy_report_updated();
        return Ok(ProbeState::Failed { summary, message });
    }

    let output = match latest_pod_in_phase(&pods, "Succeeded") {
        Some(pod) => Some(read_probe_output(&pods_api, pod).await),
        None => None,
    };
    let mut probe_results = match output {
        Some(Ok(log)) => serde_json::from_str(&log).map_err(|err| {
            ReconcileError::ResultParse(format!("failed to parse probe output as JSON: {err}"))
        })?,
        // The pod can be gone long before its Job, for example along with its node.
        unavailable => {
            let reports: Api<DynamicObject> = Api::namespaced_with(
                client.clone(),
                namespace,
                ctx.policy_report_resource().await?,
            );
            let report = get_owned(&reports, "PolicyReport", &name, uid).await?;
            match (recorded_results(report.as_ref(), job, na), unavailable) {
                (Recorded::Results(results), _) => results,
                (Recorded::Summary(summary), _) => {
                    return Ok(ProbeState::Completed {
                        summary,
                        recheck_controls: None,
                    });
                }
                (_, Some(Err(err))) => return Err(err),
                (Recorded::Unknown, _) => {
                    *checks = Some(checks::without_results(recorded, &na.spec.rules));
                    return Ok(ProbeState::Waiting { last_attempt: None });
                }
                (Recorded::Nothing, _) => {
                    let message = format!(
                        "The pod of probe job {} was deleted, and its results weren't kept. Run \
                         the probe again.",
                        job.name_any()
                    );
                    *checks = Some(checks::after_failure(recorded, &na.spec.rules, None));
                    let results = failed_probe_results(&na.spec.rules, &message, None);
                    let summary =
                        write_policy_report(ctx, na, namespace, uid, &results, None).await?;
                    return Ok(ProbeState::Failed { summary, message });
                }
            }
        }
    };

    if let Err(message) = results_of_rules(&mut probe_results, na.spec.rules.len()) {
        tracing::warn!(name, namespace, job = %job.name_any(), message, "unexpected probe output");
        *checks = Some(checks::after_failure(recorded, &na.spec.rules, None));
        let probe_results = failed_probe_results(&na.spec.rules, &message, None);
        let summary =
            write_policy_report(ctx, na, namespace, uid, &probe_results, Some(job)).await?;
        observability.record_policy_report_updated();
        return Ok(ProbeState::Failed { summary, message });
    }
    record_name_resolution(&mut probe_results, job);
    let recheck_controls = apply_controls(ctx, na, namespace, uid, &mut probe_results).await?;
    let finished_at = job_finished_at(job);
    *checks = Some(checks::after_results(
        recorded,
        &na.spec.rules,
        &probe_results,
        finished_at,
    ));
    record_probe_metrics(&probe_results, na, finished_at, observability);

    let summary = write_policy_report(ctx, na, namespace, uid, &probe_results, Some(job)).await?;
    observability.record_policy_report_updated();
    Ok(ProbeState::Completed {
        summary,
        recheck_controls,
    })
}

/// The most output to read from a probe pod, which the operator holds in memory.
/// Output that is cut off here isn't valid JSON, so it can't be taken for results.
const MAX_LOG_BYTES: i64 = 16 * 1024 * 1024;

pub async fn read_probe_output(pods: &Api<Pod>, pod: &Pod) -> Result<String, ReconcileError> {
    let name = pod.name_any();
    tracing::info!(pod = %name, "processing completed probe pod");
    let log = pods
        .logs(
            &name,
            &LogParams {
                limit_bytes: Some(MAX_LOG_BYTES),
                ..Default::default()
            },
        )
        .await?;
    if log.starts_with("unable to retrieve container logs") {
        return Err(ReconcileError::LogsUnavailable(name));
    }
    Ok(log)
}

/// What a PolicyReport says about a run whose output is gone.
#[derive(Debug, PartialEq)]
enum Recorded {
    /// The results of the run, in the format of the probe's output.
    Results(serde_json::Value),
    /// The results are there but can't be read back, only their summary.
    Summary(serde_json::Value),
    /// The report is from an older version, which didn't record the run.
    Unknown,
    Nothing,
}

/// Read the results of a Job back from the assertion's own PolicyReport.
fn recorded_results(report: Option<&DynamicObject>, job: &Job, na: &NetworkAssertion) -> Recorded {
    let Some(report) = report else {
        return Recorded::Nothing;
    };
    let summary = Recorded::Summary(report.data["summary"].clone());
    let Some(job_uid) = report.annotations().get(JOB_UID_ANNOTATION) else {
        // A one-time assertion has a single run for each spec. Older versions didn't
        // record the spec either.
        let is_current = match spec_generation(&report.metadata) {
            Some(generation) => generation == current_generation(na),
            None => na.metadata.generation == Some(1),
        };
        return if is_current && na.spec.schedule.is_none() {
            summary
        } else {
            Recorded::Unknown
        };
    };
    if Some(job_uid) != job.uid().as_ref()
        || spec_generation(&report.metadata) != Some(current_generation(na).as_str())
    {
        return Recorded::Nothing;
    }

    let entries = report.data["results"].as_array().map(Vec::as_slice);
    let entries = entries.unwrap_or_default();
    if entries.len() != na.spec.rules.len() {
        // Too many results to keep them all.
        return summary;
    }
    let assertions: Vec<_> = entries
        .iter()
        .map(|entry| {
            let properties = &entry["properties"];
            let mut result = serde_json::json!({
                "name": entry["rule"],
                "status": entry["result"],
                "message": entry["message"],
                "spec": embedded_json(&properties["spec"]),
                "data": embedded_json(&properties["data"]),
            });
            let resolution = embedded_json(&properties[NAME_RESOLUTION_PROPERTY]);
            if !resolution.is_null() {
                result[NAME_RESOLUTION_PROPERTY] = resolution;
            }
            // Only a `pass` is checked against a control, which can then change it.
            let control = embedded_json(&properties["control"]);
            if control["satisfied"] == false {
                result["status"] = serde_json::json!("pass");
                result["message"] = serde_json::Value::Null;
            }
            serde_json::json!({"name": entry["policy"], "results": [result]})
        })
        .collect();
    Recorded::Results(serde_json::json!({"assertions": assertions}))
}

/// The name and result of each rule in the probe's output, in the order of the rules.
///
/// The names can't be used to tell which rule a result is for, because the probe
/// fills in any templates in them.
fn results_of_rules(
    probe_results: &mut serde_json::Value,
    rule_count: usize,
) -> Result<Vec<(serde_json::Value, &mut serde_json::Value)>, String> {
    let results: Vec<_> = array_mut(probe_results, "assertions")
        .iter_mut()
        .filter_map(|assertion| {
            let name = assertion["name"].clone();
            match array_mut(assertion, "results") {
                [result] if result.is_object() => Some((name, result)),
                _ => None,
            }
        })
        .collect();
    if results.len() != rule_count {
        return Err(format!(
            "The probe reported a result for {} of {rule_count} rules.",
            results.len()
        ));
    }
    Ok(results)
}

pub fn array_mut<'a>(value: &'a mut serde_json::Value, key: &str) -> &'a mut [serde_json::Value] {
    value
        .get_mut(key)
        .and_then(|value| value.as_array_mut())
        .map_or(&mut [], |items| items.as_mut_slice())
}

/// Add the pod's DNS settings to the results if they aren't the default ones.
fn record_name_resolution(probe_results: &mut serde_json::Value, job: &Job) {
    let resolution = job
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref())
        .map(NameResolution::of)
        .unwrap_or_default();
    if resolution == NameResolution::default() {
        return;
    }
    let results = array_mut(probe_results, "assertions")
        .iter_mut()
        .flat_map(|assertion| array_mut(assertion, "results"));
    for result in results {
        result[NAME_RESOLUTION_PROPERTY] = serde_json::json!(resolution);
    }
}

/// Turn `pass` results that aren't backed by their rule's control into errors.
///
/// Returns when to look at the controls again, if that can still change a result.
async fn apply_controls(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
    uid: &str,
    probe_results: &mut serde_json::Value,
) -> Result<Option<Duration>, ReconcileError> {
    let controls = na
        .spec
        .rules
        .iter()
        .map(Control::of)
        .collect::<Result<Vec<_>, _>>()
        .map_err(ReconcileError::InvalidSpec)?;
    if controls.iter().all(Option::is_none) {
        return Ok(None);
    }

    let reports: Api<DynamicObject> = Api::namespaced_with(
        ctx.kube_client.clone(),
        namespace,
        ctx.policy_report_resource().await?,
    );
    let own_report = get_owned(&reports, "PolicyReport", &na.name_any(), uid).await?;
    let generation = current_generation(na);
    let now = chrono::Utc::now().timestamp();

    let mut recheck: Option<Duration> = None;
    let results =
        results_of_rules(probe_results, controls.len()).map_err(ReconcileError::ResultParse)?;
    for (control, (name, result)) in controls.iter().zip(results) {
        let Some(control) = control else { continue };
        if result["status"] != "pass" {
            continue;
        }
        let earlier = accepted_earlier(result, &name, &generation, own_report.as_ref());
        look_up_control(ctx, control, namespace, result)
            .await?
            .or_earlier(earlier)
            .apply(result);
        recheck = [recheck, recheck_after(control, result, now)]
            .into_iter()
            .flatten()
            .min();
    }
    Ok(recheck)
}

/// Fetch a control's assertion and PolicyReport, and compare them to a result.
async fn look_up_control(
    ctx: &OperatorContext,
    control: &Control,
    own_namespace: &str,
    result: &serde_json::Value,
) -> Result<Verdict, ReconcileError> {
    let client = &ctx.kube_client;
    let namespace = control.namespace.as_deref().unwrap_or(own_namespace);
    let assertions: Api<DeserializeGuard<NetworkAssertion>> =
        Api::namespaced(client.clone(), namespace);
    // A malformed one can't be a control, and its owner must not be able to keep this
    // assertion from being judged.
    let target = assertions
        .get_opt(&control.assertion)
        .await?
        .and_then(|target| target.0.ok());

    let name = &control.assertion;
    let is_same_namespace = namespace == own_namespace;
    let target = target.filter(|na| is_same_namespace || allows_control_from(na, own_namespace));
    let Some(target) = target else {
        // Doesn't say which it is, so that this can't be used to find out what
        // exists in other namespaces.
        let problem = if is_same_namespace {
            format!("NetworkAssertion {name} doesn't exist")
        } else {
            format!(
                "NetworkAssertion {name} doesn't exist in namespace {namespace}, or doesn't allow \
                 controls from namespace {own_namespace} with the \
                 {ALLOW_CONTROL_ANNOTATION} annotation"
            )
        };
        return Ok(Verdict::unavailable(control, own_namespace, problem));
    };

    let reports: Api<DynamicObject> = Api::namespaced_with(
        client.clone(),
        namespace,
        ctx.policy_report_resource().await?,
    );
    let report = reports.get_opt(name).await?;
    Ok(check_control(
        control,
        own_namespace,
        result,
        &target,
        report.as_ref(),
    ))
}

/// Record how long each check took, once for each run.
fn record_probe_metrics(
    probe_results: &serde_json::Value,
    na: &NetworkAssertion,
    finished_at: Option<DateTime<Utc>>,
    observability: &crate::observability::OperatorObservability,
) {
    let Some(finished_at) = finished_at else {
        return;
    };
    let assertion_name = na.name_any();
    let assertions = probe_results["assertions"].as_array().into_iter().flatten();
    for (rule, assertion) in na.spec.rules.iter().zip(assertions) {
        let result = &assertion["results"][0];
        let Some(duration) = duration_seconds(result) else {
            continue;
        };
        // The latest run is read again on every reconcile.
        if is_new_run(recorded_checks(na), &rule.name, finished_at) {
            let probe_type = result["spec"]["type"].as_str().unwrap_or("unknown");
            observability.record_probe_duration(&assertion_name, probe_type, duration);
        }
    }
}

// ---------------------------------------------------------------------------
// PolicyReport
// ---------------------------------------------------------------------------

/// Create or update the PolicyReport from the results of a probe for the current spec.
///
/// The API version is discovered from the cluster (see
/// [`OperatorContext::policy_report_resource`]) because the shared `wgpolicyk8s.io`
/// CRDs are distributed by several projects that serve different version sets.
///
/// `job` is the Job that the results are from, if any. Returns the summary of the
/// results.
async fn write_policy_report(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    namespace: &str,
    uid: &str,
    probe_results: &serde_json::Value,
    job: Option<&Job>,
) -> Result<serde_json::Value, ReconcileError> {
    let assertion_name = na.name_any();
    let api_resource = ctx.policy_report_resource().await?;

    let owner_ref = na
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    let mut report_results = convert_results_for_policy_report(probe_results);

    // Truncate results if necessary
    let max_results = ctx.config.policy_report_max_results;
    if report_results.len() > max_results {
        let start = report_results.len() - max_results;
        report_results = report_results.split_off(start);
    }
    omit_large_details(&mut report_results);

    let mut labels = common_labels(&assertion_name);
    labels.insert(
        "policy.kubernetes.io/engine".to_string(),
        "netcheck".to_string(),
    );

    let mut annotations = spec_generation_annotation(na);
    annotations.extend([
        (
            JOB_UID_ANNOTATION.to_string(),
            job.and_then(|job| job.uid()).unwrap_or_default(),
        ),
        ("category".to_string(), "Network".to_string()),
        ("created-by".to_string(), "netcheck".to_string()),
        (
            "netcheck-operator-version".to_string(),
            env!("CARGO_PKG_VERSION").to_string(),
        ),
    ]);

    let summary = summarize_results(probe_results);
    let mut report = DynamicObject::new(&assertion_name, api_resource);
    report.metadata = ObjectMeta {
        name: Some(assertion_name.clone()),
        namespace: Some(namespace.to_string()),
        labels: Some(labels),
        annotations: Some(annotations),
        owner_references: Some(vec![owner_ref]),
        ..Default::default()
    };
    report.data = serde_json::json!({
        "results": report_results,
        "summary": summary,
    });

    let api: Api<DynamicObject> =
        Api::namespaced_with(ctx.kube_client.clone(), namespace, api_resource);
    write_owned(&api, "PolicyReport", uid, &report, |existing| {
        existing.data["results"] = report.data["results"].clone();
        existing.data["summary"] = report.data["summary"].clone();
    })
    .await
    .map_err(ReconcileError::or_report_rejected)?;

    tracing::info!(
        assertion = %assertion_name,
        api_version = %api_resource.api_version,
        "upserted PolicyReport"
    );
    Ok(summary)
}

/// Replace the results in the assertion's PolicyReport, if it has one, with an error.
async fn report_error(
    ctx: &OperatorContext,
    na: &NetworkAssertion,
    error: &ReconcileError,
) -> Result<(), ReconcileError> {
    let (Some(namespace), Some(uid)) = (na.namespace(), na.uid()) else {
        return Ok(());
    };
    let reports: Api<DynamicObject> = Api::namespaced_with(
        ctx.kube_client.clone(),
        &namespace,
        ctx.policy_report_resource().await?,
    );
    let report = reports.get_opt(&na.name_any()).await?;
    if report.is_some_and(|report| is_controlled_by(&report.metadata, &uid)) {
        // Without a time, so that repeating this doesn't change the report.
        let unknown_rule = [Rule {
            name: na.name_any(),
            fields: BTreeMap::new(),
        }];
        // A report without any results would look like nothing is wrong.
        let rules = match na.spec.rules.as_slice() {
            [] => &unknown_rule,
            rules => rules,
        };
        let results = failed_probe_results(rules, &error.to_string(), None);
        write_policy_report(ctx, na, &namespace, &uid, &results, None).await?;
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

            let mut properties = serde_json::json!({
                "spec": test_result.get("spec").map(|v| v.to_string()).unwrap_or_default(),
                "data": test_result.get("data").map(|v| v.to_string()).unwrap_or_default(),
            });
            if let Some(control) = test_result.get("control") {
                properties["control"] = serde_json::json!(control.to_string());
            }
            if let Some(resolution) = test_result.get(NAME_RESOLUTION_PROPERTY) {
                properties[NAME_RESOLUTION_PROPERTY] = serde_json::json!(resolution.to_string());
            }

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

/// The most that the results in a PolicyReport may take up. etcd refuses requests
/// over 1.5 MiB, and the rest of the object needs some space too.
const MAX_REPORT_BYTES: usize = 1024 * 1024;

/// The longest detail to keep once the results are too large.
const MAX_DETAIL_BYTES: usize = 1024;

/// Take long details, such as a response body, out of results that are too large.
///
/// A destination decides how much it sends. That must not keep a result out of the
/// report, where an earlier one would remain.
fn omit_large_details(results: &mut [serde_json::Value]) {
    let size = |value: &serde_json::Value| value.to_string().len();
    if results.iter().map(size).sum::<usize>() <= MAX_REPORT_BYTES {
        return;
    }
    let omitted = serde_json::json!("(omitted because the results are too large)");
    for result in results {
        for key in ["spec", "data"] {
            let property = &mut result["properties"][key];
            let mut details = embedded_json(property);
            for detail in details
                .as_object_mut()
                .into_iter()
                .flat_map(|d| d.values_mut())
            {
                if size(detail) > MAX_DETAIL_BYTES {
                    *detail = omitted.clone();
                }
            }
            *property = serde_json::json!(details.to_string());
        }
    }
}

/// Convert an ISO 8601 timestamp string to Kubernetes meta/v1.Timestamp format.
pub fn convert_iso_timestamp(iso: &str) -> serde_json::Value {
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
    use crate::context::ProbePodConfig;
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
                workload_ref: None,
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
            probe_pod: ProbePodConfig::default(),
            agent_image: "ghcr.io/hardbyte/netchecks-agent:test".to_string(),
            agent_image_pull_policy: "IfNotPresent".to_string(),
            agent_resources: None,
            policy_report_max_results: 100,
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
        let job =
            build_job(&na, build_job_spec(&na, &config, None).unwrap()).expect("should build job");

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
        let cron = build_cron_job(
            &na,
            build_job_spec(&na, &config, None).unwrap(),
            "*/5 * * * *",
        )
        .expect("should build cronjob");

        assert_eq!(cron.metadata.name.as_deref(), Some("scheduled"));
        let spec = &cron.spec;
        assert_eq!(spec.schedule, "*/5 * * * *");
        assert!(spec.job_template.spec.is_some());
    }

    #[test]
    fn cron_job_records_the_generation_and_its_own_labels_on_jobs() {
        let mut na = test_network_assertion("scheduled", vec![simple_http_rule()]);
        na.metadata.generation = Some(7);
        na.spec.template = Some(serde_json::json!({"metadata": {"labels": {
            "app.kubernetes.io/instance": "my-app",
            "netchecks.io/assertion": "other",
            "job-name": "other",
            "batch.kubernetes.io/controller-uid": "other",
        }}}));
        let job_spec = build_job_spec(&na, &test_config(), None).unwrap();
        let cron = build_cron_job(&na, job_spec, "@hourly").unwrap();

        let job_metadata = cron.spec.job_template.metadata.unwrap();
        let labels = job_metadata.labels.as_ref().unwrap();
        assert_eq!(labels["app.kubernetes.io/name"], "netchecks");
        assert_eq!(labels["app.kubernetes.io/instance"], "scheduled");
        assert_eq!(spec_generation(&job_metadata), Some("7"));

        // The pod keeps the author's labels so that policies select it.
        let pod_template = cron.spec.job_template.spec.unwrap().template;
        let labels = pod_template.metadata.unwrap().labels.unwrap();
        assert_eq!(labels["app.kubernetes.io/instance"], "my-app");
        assert_eq!(labels[ASSERTION_LABEL], "scheduled");
        assert!(!labels.contains_key("job-name"));
        assert!(!labels.contains_key("batch.kubernetes.io/controller-uid"));
    }

    #[test]
    fn names_kubernetes_would_reject_are_invalid() {
        let mut na = test_network_assertion(&"a".repeat(63), vec![simple_http_rule()]);
        assert!(validate_name(&na).is_ok());
        na.spec.schedule = Some("@hourly".to_string());
        assert!(validate_name(&na).is_err());
        na.metadata.name = Some("a".repeat(52));
        assert!(validate_name(&na).is_ok());
        na.spec.schedule = None;
        na.metadata.name = Some("a".repeat(64));
        assert!(validate_name(&na).is_err());
    }

    #[test]
    fn results_of_an_older_spec_are_not_current() {
        let mut na = test_network_assertion("edited", vec![simple_http_rule()]);
        let unannotated = finished_job("job", "2026-01-01T00:00:00Z", "Complete");
        let mut job = unannotated.clone();
        job.metadata.annotations = Some(spec_generation_annotation(&na));
        assert!(is_for_current_spec(&job, &na));
        assert!(is_for_current_spec(&unannotated, &na));
        na.metadata.generation = Some(2);
        assert!(!is_for_current_spec(&job, &na));
        assert!(!is_for_current_spec(&unannotated, &na));
    }

    #[test]
    fn results_survive_the_loss_of_the_pod() {
        let mut na = test_network_assertion("a", vec![simple_http_rule(), simple_http_rule()]);
        let mut job = finished_job("job", "2026-01-01T00:00:00Z", "Complete");
        job.metadata.uid = Some("run-1".to_string());
        // What the probe reports, then what applying the controls makes of it
        let output = serde_json::json!({"assertions": [
            {"name": "blocked", "results": [{
                "name": "blocked", "status": "pass",
                "spec": {"type": "tcp", "host": "db", "port": 1},
                "data": {"outcome": "blocked", "endTimestamp": "2026-01-01T00:00:00+00:00"},
                "nameResolution": {"dnsPolicy": "Default"},
            }]},
            {"name": "other", "results": [{
                "name": "other", "status": "fail", "message": "why", "spec": {}, "data": {},
            }]},
        ]});
        let mut judged = output.clone();
        let result = &mut judged["assertions"][0]["results"][0];
        result["status"] = serde_json::json!("error");
        result["message"] = serde_json::json!("the control failed");
        result["control"] = serde_json::json!({"satisfied": false});
        let report = |uid: Option<&str>| -> DynamicObject {
            let mut annotations = serde_json::json!(spec_generation_annotation(&na));
            if let Some(uid) = uid {
                annotations[JOB_UID_ANNOTATION] = serde_json::json!(uid);
            }
            serde_json::from_value(serde_json::json!({
                "metadata": {"annotations": annotations},
                "results": convert_results_for_policy_report(&judged),
                "summary": {"error": 1, "fail": 1},
            }))
            .unwrap()
        };
        let (current, other_run, old) = (report(Some("run-1")), report(Some("")), report(None));

        let Recorded::Results(mut results) = recorded_results(Some(&current), &job, &na) else {
            panic!("the results should be readable");
        };
        // So that the control can still be satisfied later
        assert_eq!(
            convert_results_for_policy_report(&results),
            convert_results_for_policy_report(&output)
        );
        assert!(results_of_rules(&mut results, 2).is_ok());

        let summary = || Recorded::Summary(serde_json::json!({"error": 1, "fail": 1}));
        assert_eq!(recorded_results(None, &job, &na), Recorded::Nothing);
        assert_eq!(
            recorded_results(Some(&other_run), &job, &na),
            Recorded::Nothing
        );
        assert_eq!(recorded_results(Some(&old), &job, &na), summary());
        na.spec.schedule = Some("@hourly".to_string());
        assert_eq!(recorded_results(Some(&old), &job, &na), Recorded::Unknown);
        na.spec.rules.pop();
        assert_eq!(recorded_results(Some(&current), &job, &na), summary());
        na.metadata.generation = Some(2);
        assert_eq!(
            recorded_results(Some(&current), &job, &na),
            Recorded::Nothing
        );
    }

    #[test]
    fn runs_are_limited_in_time_and_give_policies_time_to_apply() {
        let na = test_network_assertion("test", vec![simple_http_rule()]);
        let mut config = test_config();
        config.probe_pod.active_deadline_seconds = 60.try_into().unwrap();
        config.probe_pod.start_delay_seconds = 7;
        config.probe_pod.recheck_delay_seconds = 9;
        let job_spec = build_job_spec(&na, &config, None).unwrap();
        assert_eq!(job_spec.active_deadline_seconds, Some(60));
        let container = &job_spec.template.spec.as_ref().unwrap().containers[0];
        let env: Vec<_> = container.env.iter().flatten().collect();
        let env: Vec<_> = env
            .iter()
            .map(|env| (env.name.as_str(), env.value.as_deref()))
            .collect();
        assert_eq!(
            env,
            [
                ("NETCHECK_START_DELAY", Some("7")),
                ("NETCHECK_RECHECK_DELAY", Some("9")),
            ]
        );

        let cron_job = build_cron_job(&na, job_spec, "@hourly").unwrap();
        assert_eq!(cron_job.spec.concurrency_policy.as_deref(), Some("Forbid"));
    }

    #[test]
    fn a_job_that_ran_out_of_time_says_so() {
        let mut job = finished_job("slow", "2026-01-01T00:00:00Z", "Failed");
        let pods = [failed_pod(
            "slow-1",
            serde_json::json!({"containerStatuses": [{"name": "netcheck", "state": {"terminated": {"exitCode": 1, "reason": "Error"}}, "ready": false, "restartCount": 0, "image": "", "imageID": ""}]}),
        )];
        assert!(describe_probe_failure(&job, &pods).contains("exit code 1"));
        job.status.as_mut().unwrap().conditions.as_mut().unwrap()[0].reason =
            Some("DeadlineExceeded".to_string());
        let message = describe_probe_failure(&job, &pods);
        assert!(message.contains("slow didn't finish in time"), "{message}");
    }

    #[test]
    fn results_are_matched_to_rules_by_position() {
        let result = |status: &str| serde_json::json!({"status": status});
        // The probe fills in templates in names, and names don't have to be unique.
        let mut output = serde_json::json!({"assertions": [
            {"name": "filled-in", "results": [result("pass")]},
            {"name": "filled-in", "results": [result("fail")]},
        ]});
        let results = results_of_rules(&mut output, 2).unwrap();
        assert_eq!(results[0].0, "filled-in");
        assert_eq!(results[0].1["status"], "pass");
        assert_eq!(results[1].1["status"], "fail");

        assert!(results_of_rules(&mut output, 1).is_err());
        assert!(results_of_rules(&mut output, 3).is_err());
        for mut unexpected in [
            serde_json::json!({"assertions": [{"name": "a", "results": []}]}),
            serde_json::json!({"assertions": [{"name": "a", "results": [result("pass"), result("pass")]}]}),
            serde_json::json!({"assertions": [{"name": "a"}]}),
            serde_json::json!({"assertions": [1]}),
            serde_json::json!({}),
            serde_json::json!([]),
            serde_json::json!(1),
        ] {
            assert!(
                results_of_rules(&mut unexpected, 1).is_err(),
                "{unexpected}"
            );
        }
    }

    #[test]
    fn unusual_dns_settings_are_recorded_with_the_results() {
        let mut output =
            serde_json::json!({"assertions": [{"name": "a", "results": [{"status": "pass"}]}]});
        let mut job = finished_job("job", "2026-01-01T00:00:00Z", "Complete");
        let pod = PodSpec {
            dns_policy: Some("ClusterFirst".to_string()),
            ..Default::default()
        };
        let template = &mut job.spec.as_mut().unwrap().template;
        template.spec = Some(pod);
        record_name_resolution(&mut output, &job);
        let entry = &convert_results_for_policy_report(&output)[0];
        assert_eq!(entry["properties"].get(NAME_RESOLUTION_PROPERTY), None);

        let template = &mut job.spec.as_mut().unwrap().template;
        template.spec.as_mut().unwrap().dns_policy = Some("Default".to_string());
        record_name_resolution(&mut output, &job);
        let entry = &convert_results_for_policy_report(&output)[0];
        assert_eq!(
            entry["properties"][NAME_RESOLUTION_PROPERTY],
            r#"{"dnsPolicy":"Default"}"#
        );
    }

    #[test]
    fn unchanged_conditions_keep_their_transition_time() {
        let mut na = test_network_assertion("test", vec![simple_http_rule()]);
        let old = StatusCondition {
            last_transition_time: "2026-01-01T00:00:00Z".to_string(),
            ..build_condition("True", "ProbeComplete", "1 pass")
        };
        na.status = Some(crate::crd::NetworkAssertionStatus {
            conditions: vec![old.clone()],
            ..Default::default()
        });
        let same = keep_transition_time(build_condition("True", "ProbeComplete", "2 pass"), &na);
        assert_eq!(same.last_transition_time, old.last_transition_time);
        assert_eq!(same.message, "2 pass");
        let failed = keep_transition_time(build_condition("False", "ProbeFailed", ""), &na);
        assert_ne!(failed.last_transition_time, old.last_transition_time);
    }

    #[test]
    fn only_lasting_errors_invalidate_results() {
        let missing = ReconcileError::WorkloadNotFound {
            kind: WorkloadKind::Deployment,
            name: "gone".to_string(),
        };
        assert!(missing.invalidates_results());
        assert!(ReconcileError::InvalidSpec(String::new()).invalidates_results());
        let discovery = ReconcileError::PolicyReportDiscovery(DiscoveryError::GroupMissing);
        assert!(!discovery.invalidates_results());
    }

    #[test]
    fn malformed_object_is_reported_without_quoting_it() {
        for (spec, expected) in [
            (
                serde_json::json!({"rules": [], "context": "hunter2"}),
                "expected a sequence",
            ),
            (
                serde_json::json!({"rules": [], "schedule": 5}),
                "expected a string",
            ),
            (serde_json::json!({}), "missing field rules"),
        ] {
            let object = serde_json::json!({
                "apiVersion": "netchecks.io/v1",
                "kind": "NetworkAssertion",
                "metadata": {"name": "bad", "namespace": "default", "uid": "u"},
                "spec": spec,
            });
            let guard: DeserializeGuard<NetworkAssertion> = serde_json::from_value(object).unwrap();
            let invalid = guard.0.unwrap_err();
            let message = describe_invalid_object(&invalid);
            assert!(message.contains(expected), "{message}");
            assert!(!message.contains("hunter2"), "{message}");

            let na = without_spec(&invalid);
            assert_eq!(na.name_any(), "bad");
            assert_eq!(na.uid().as_deref(), Some("u"));
        }
    }

    #[test]
    fn only_a_refused_report_invalidates_results() {
        for (code, message, invalidates) in [
            (500, "etcdserver: request is too large", true),
            (500, "trying to send message larger than max", true),
            (413, "", true),
            (422, "", true),
            (500, "etcdserver: request timed out", false),
            (403, "", false),
            (429, "", false),
        ] {
            let status = kube::core::Status::failure(message, "")
                .with_code(code)
                .boxed();
            let err = ReconcileError::Kube(kube::Error::Api(status)).or_report_rejected();
            assert_eq!(err.invalidates_results(), invalidates, "{code} {message}");
        }
    }

    #[test]
    fn large_details_are_only_omitted_from_large_results() {
        let results = |size: usize| {
            convert_results_for_policy_report(&serde_json::json!({"assertions": [{
                "name": "a",
                "results": [{
                    "name": "a",
                    "status": "fail",
                    "spec": {"type": "http", "url": "http://example.com"},
                    "data": {"outcome": "reached", "body": "x".repeat(size)},
                }],
            }]}))
        };
        let mut small = results(10_000);
        omit_large_details(&mut small);
        assert_eq!(small, results(10_000));

        let mut large = results(2_000_000);
        omit_large_details(&mut large);
        assert!(serde_json::json!(large).to_string().len() < 2_000);
        assert_eq!(large[0]["result"], "fail");
        let data = embedded_json(&large[0]["properties"]["data"]);
        assert_eq!(data["outcome"], "reached");
        let spec = embedded_json(&large[0]["properties"]["spec"]);
        assert_eq!(spec["url"], "http://example.com");
    }

    #[test]
    fn only_a_refused_probe_invalidates_results_after_a_failed_write() {
        for (code, invalidates) in [
            (400, true),
            (403, true),
            (422, true),
            (409, false),
            (429, false),
            (500, false),
        ] {
            let status = kube::core::Status::failure("spec.schedule: Invalid value", "")
                .with_code(code)
                .boxed();
            let err = ReconcileError::Kube(kube::Error::Api(status)).or_probe_rejected("CronJob");
            assert_eq!(err.invalidates_results(), invalidates, "{code}");
        }
    }

    #[test]
    fn probe_pod_is_restricted_and_never_ready() {
        let mut na = test_network_assertion("test", vec![simple_http_rule()]);
        na.spec.template = Some(serde_json::json!({"spec": {
            "securityContext": {"runAsUser": 0},
            "hostNetwork": true,
            "containers": [{"name": "netcheck", "securityContext": {"privileged": true}}],
        }}));
        let job_spec = build_job_spec(&na, &test_config(), None).unwrap();
        let pod_spec = job_spec.template.spec.unwrap();
        let defaults = ProbePodConfig::default();

        assert_eq!(
            pod_spec.security_context,
            Some(defaults.pod_security_context)
        );
        assert_eq!(pod_spec.containers.len(), 1);
        assert_eq!(
            pod_spec.containers[0].security_context,
            Some(defaults.security_context)
        );
        assert_eq!(pod_spec.host_network, None);
        assert_eq!(
            pod_spec.readiness_gates.unwrap()[0].condition_type,
            NEVER_READY_GATE
        );
    }

    #[test]
    fn assertion_template_overrides_the_configured_pod_settings() {
        let mut config = test_config();
        config.probe_pod = ProbePodConfig::from_json(
            r#"{
                "imagePullSecrets": [{"name": "registry"}],
                "podAnnotations": {"team": "network", "tier": "default"},
                "nodeSelector": {"pool": "probes"},
                "tolerations": [{"key": "probes"}],
                "affinity": {"podAffinity": {}}
            }"#,
        );
        let mut na = test_network_assertion("test", vec![simple_http_rule()]);
        let template = build_job_spec(&na, &config, None).unwrap().template;
        let pod_spec = template.spec.unwrap();
        assert_eq!(template.metadata.unwrap().annotations.unwrap().len(), 2);
        assert_eq!(pod_spec.image_pull_secrets.unwrap()[0].name, "registry");
        assert_eq!(pod_spec.node_selector.unwrap()["pool"], "probes");
        assert_eq!(
            pod_spec.tolerations.unwrap()[0].key.as_deref(),
            Some("probes")
        );
        assert!(pod_spec.affinity.unwrap().pod_affinity.is_some());

        na.spec.template = Some(serde_json::json!({
            "metadata": {"annotations": {"tier": "agents"}},
            "spec": {
                "tolerations": [{"key": "agents"}],
                "affinity": {"nodeAffinity": {}},
            },
        }));
        let template = build_job_spec(&na, &config, None).unwrap().template;
        let annotations = template.metadata.unwrap().annotations.unwrap();
        assert_eq!(annotations["team"], "network");
        assert_eq!(annotations["tier"], "agents");
        let pod_spec = template.spec.unwrap();
        let tolerations = pod_spec.tolerations.unwrap();
        assert_eq!(tolerations.len(), 1);
        assert_eq!(tolerations[0].key.as_deref(), Some("agents"));
        assert!(pod_spec.affinity.as_ref().unwrap().pod_affinity.is_none());
        assert!(pod_spec.affinity.unwrap().node_affinity.is_some());
    }

    #[test]
    fn labels_come_from_the_template_then_the_workload_then_the_operator() {
        let mut na = test_network_assertion("stand-in", vec![simple_http_rule()]);
        na.spec.template = Some(serde_json::json!({
            "metadata": {"labels": {"app.kubernetes.io/version": "canary"}},
            "spec": {"serviceAccountName": "override"},
        }));
        let workload: PodTemplateSpec = serde_json::from_value(serde_json::json!({
            "metadata": {"labels": {
                "app.kubernetes.io/name": "shop",
                "app.kubernetes.io/instance": "shop-prod",
                "app.kubernetes.io/version": "1.2.3",
                "app.kubernetes.io/component": "api",
                "netchecks.io/assertion": "other",
            }},
            "spec": {"serviceAccountName": "shop", "containers": []},
        }))
        .unwrap();
        let job_spec = build_job_spec(&na, &test_config(), Some(&workload)).unwrap();

        let check_pod = |template: PodTemplateSpec| {
            let labels = template.metadata.unwrap().labels.unwrap();
            assert_eq!(labels["app.kubernetes.io/name"], "shop");
            assert_eq!(labels["app.kubernetes.io/instance"], "shop-prod");
            assert_eq!(labels["app.kubernetes.io/component"], "api");
            assert_eq!(labels["app.kubernetes.io/version"], "canary");
            assert_eq!(labels[ASSERTION_LABEL], "stand-in");
            let pod_spec = template.spec.unwrap();
            assert_eq!(pod_spec.service_account_name.as_deref(), Some("override"));
            assert!(pod_spec.readiness_gates.is_some());
        };

        let job = build_job(&na, job_spec.clone()).unwrap();
        let instance = "app.kubernetes.io/instance";
        assert_eq!(job.metadata.labels.unwrap()[instance], "stand-in");
        check_pod(job.spec.unwrap().template);

        let cron_job = build_cron_job(&na, job_spec, "@hourly").unwrap();
        let job_template = cron_job.spec.job_template;
        assert_eq!(
            job_template.metadata.unwrap().labels.unwrap()[instance],
            "stand-in"
        );
        check_pod(job_template.spec.unwrap().template);
    }

    #[test]
    fn control_is_reported_but_not_passed_to_the_probe() {
        let mut rule = simple_http_rule();
        rule.fields.insert(
            "control".to_string(),
            serde_json::json!({"assertion": "a", "rule": "b"}),
        );
        assert!(transform_rule_for_config(&rule).get("control").is_none());

        let results = convert_results_for_policy_report(&serde_json::json!({"assertions": [{
            "name": "r",
            "results": [{"status": "pass", "control": {"satisfied": true}}, {"status": "pass"}],
        }]}));
        assert_eq!(results[0]["properties"]["control"], r#"{"satisfied":true}"#);
        assert!(results[1]["properties"].get("control").is_none());
    }

    #[test]
    fn malformed_template_fields_are_rejected() {
        let mut na = test_network_assertion("test", vec![simple_http_rule()]);
        na.spec.template = Some(serde_json::json!({"spec": {"tolerations": {"key": "a"}}}));
        let error = build_job_spec(&na, &test_config(), None).unwrap_err();
        assert!(matches!(error, ReconcileError::InvalidSpec(_)));
        assert!(error.to_string().contains("spec.template.spec.tolerations"));
    }

    #[test]
    fn build_job_spec_mounts_config_volume() {
        let na = test_network_assertion("test", vec![simple_http_rule()]);
        let config = test_config();
        let job_spec = build_job_spec(&na, &config, None).unwrap();

        let volumes = job_spec
            .template
            .spec
            .as_ref()
            .unwrap()
            .volumes
            .as_ref()
            .unwrap();
        assert!(volumes.iter().any(|v| v.name == "netcheck-rules"));
        let pod_spec = job_spec.template.spec.as_ref().unwrap();
        assert_eq!(pod_spec.automount_service_account_token, Some(false));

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
        let job_spec = build_job_spec(&na, &config, None).unwrap();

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
        let job_spec = build_job_spec(&na, &config, None).unwrap();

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
        let job_spec = build_job_spec(&na, &config, None).unwrap();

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
        let job_spec = build_job_spec(&na, &config, None).unwrap();

        let container = &job_spec.template.spec.as_ref().unwrap().containers[0];
        assert!(container.resources.is_none());
    }

    #[test]
    fn scheduled_and_one_off_probes_use_runtime_class() {
        let mut na = test_network_assertion("sandboxed", vec![simple_http_rule()]);
        na.spec.template = Some(serde_json::json!({
            "spec": {"runtimeClassName": "gvisor"}
        }));

        let job = build_job(&na, build_job_spec(&na, &test_config(), None).unwrap()).unwrap();
        let job_pod_spec = job.spec.unwrap().template.spec.unwrap();
        assert_eq!(job_pod_spec.runtime_class_name.as_deref(), Some("gvisor"));

        let cron_job = build_cron_job(
            &na,
            build_job_spec(&na, &test_config(), None).unwrap(),
            "@hourly",
        )
        .unwrap();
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

        apply_template_overrides(&mut template, &overrides).unwrap();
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
        assert_eq!(transformed["sensitive"], false);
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
        assert_eq!(transformed["sensitive"], true);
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

        apply_template_overrides(&mut template, &overrides).unwrap();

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

        apply_template_overrides(&mut template, &overrides).unwrap();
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

    #[test]
    fn latest_finished_job_prefers_newer_failure_over_older_success() {
        let jobs = [
            finished_job("failed", "2026-01-01T00:01:00Z", "Failed"),
            finished_job("passed", "2026-01-01T00:00:00Z", "Complete"),
        ];
        assert_eq!(latest_finished_job(&jobs).unwrap().name_any(), "failed");
    }

    #[test]
    fn latest_finished_job_prefers_newer_success_over_older_failure() {
        let jobs = [
            finished_job("failed", "2026-01-01T00:00:00Z", "Failed"),
            finished_job("passed", "2026-01-01T00:01:00Z", "Complete"),
        ];
        assert_eq!(latest_finished_job(&jobs).unwrap().name_any(), "passed");
    }

    #[test]
    fn latest_finished_job_ignores_running_and_deleted_jobs() {
        let mut running = finished_job("running", "2026-01-01T00:02:00Z", "Complete");
        running.status = None;
        let mut deleted = finished_job("deleted", "2026-01-01T00:01:00Z", "Complete");
        deleted.metadata.deletion_timestamp = deleted.metadata.creation_timestamp.clone();
        assert!(latest_finished_job(&[running, deleted]).is_none());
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
    fn only_a_probe_that_ran_counts_as_a_run() {
        let job = finished_job("job", "2026-01-01T00:00:00Z", "Failed");
        let terminated = |reason: &str| {
            let status = serde_json::json!({"containerStatuses": [{
                "name": "netcheck", "image": "", "imageID": "", "ready": false, "restartCount": 0,
                "state": {"terminated": {"reason": reason, "exitCode": 1}},
            }]});
            failed_pod("p", status)
        };
        let evicted = failed_pod("p", serde_json::json!({"reason": "Evicted"}));

        let crashed_at = probe_crashed_at(&job, &[evicted.clone(), terminated("Error")]);
        assert_eq!(crashed_at, Some("2026-01-01T00:10:00Z".parse().unwrap()));
        assert_eq!(probe_crashed_at(&job, &[evicted]), None);
        assert_eq!(probe_crashed_at(&job, &[terminated("StartError")]), None);
        assert_eq!(probe_crashed_at(&job, &[]), None);
    }

    #[test]
    fn error_does_not_leave_results_that_no_longer_apply() {
        let mut na = test_network_assertion("na", vec![simple_http_rule()]);
        na.metadata.generation = Some(2);
        let check = |result: &str| -> Vec<CheckStatus> {
            serde_json::from_value(serde_json::json!([{"name": "http-check", "result": result}]))
                .unwrap()
        };
        na.status = Some(crate::crd::NetworkAssertionStatus {
            observed_generation: Some(2),
            checks: check("pass"),
            ..Default::default()
        });
        let temporary = ReconcileError::MissingNamespace;
        assert_eq!(checks_after_error(&na, &temporary, None), None);
        // Found before the PolicyReport couldn't be written
        assert_eq!(
            checks_after_error(&na, &temporary, Some(check("fail"))),
            Some(check("fail"))
        );
        let rejected = ReconcileError::ReportRejected("too large".into());
        assert_eq!(
            checks_after_error(&na, &rejected, Some(check("fail"))),
            Some(check("fail"))
        );
        assert_eq!(
            checks_after_error(&na, &ReconcileError::InvalidSpec("".into()), None),
            Some(check("error"))
        );

        na.metadata.generation = Some(3);
        assert_eq!(
            checks_after_error(&na, &temporary, None),
            Some(check("unknown"))
        );
        assert_eq!(
            checks_after_error(&na, &temporary, Some(check("fail"))),
            Some(check("fail"))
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
