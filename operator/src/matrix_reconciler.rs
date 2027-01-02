//! Reconciliation of `NetworkMatrix` resources.
//!
//! A round starts one probe Job per source, in the source's namespace, and is judged
//! as a whole once every Job has finished. The status says which round is running.
//! Everything else about a round is on its Jobs, so the operator can restart at any
//! time, and results don't depend on pods staying around.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use croner::parser::{CronParser, Seconds, Year};
use croner::Cron;
use k8s_openapi::api::batch::v1::Job;
use k8s_openapi::api::core::v1::{
    DownwardAPIVolumeFile, DownwardAPIVolumeSource, ObjectFieldSelector, Pod, PodTemplateSpec,
    Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DynamicObject, ListParams, PostParams};
use kube::runtime::controller::Action;
use kube::{Resource, ResourceExt};

use crate::context::{OperatorConfig, OperatorContext};
use crate::control::NameResolution;
use crate::crd::common_labels;
use crate::finished_pods::reset_labels_of_job;
use crate::matrix::{
    judge, parse_probe_output, probe_config, short_hash, spec_hash, Cell, CellResult, Declared,
    MatrixCondition, NetworkMatrix, NetworkMatrixSpec, NetworkMatrixStatus, Outcome, Round, Source,
    SourceResult, Summary,
};
use crate::ownership::{create_owned, delete_owned, jobs_controlled_by, pods_of_job, write_owned};
use crate::reconciler::{
    describe_probe_failure, is_finished, job_has_condition, latest_pod_in_phase, probe_job_spec,
    probe_labels_for, probe_pod_template, protect_reserved_labels, read_probe_output,
    ReconcileError,
};
use crate::workload::{copy_network_identity, list_workloads};

/// Label with the matrix's name on its Jobs and probe pods.
pub const MATRIX_LABEL: &str = "netchecks.io/matrix";

/// The round that a Job is part of.
const ROUND_ANNOTATION: &str = "netchecks.io/round";

/// The workload that a Job stands in for, as its kind and name.
const WORKLOAD_ANNOTATION: &str = "netchecks.io/workload";

/// The [`SourceResult`] of a finished Job.
const RESULT_ANNOTATION: &str = "netchecks.io/result";

/// The probe's configuration, which its pod mounts as a file. This ties it to the
/// Job, unlike a ConfigMap, which could change before the pod starts.
const CONFIG_ANNOTATION: &str = "netchecks.io/config";

/// Reason of the condition for a schedule that can't be parsed.
pub(crate) const INVALID_SCHEDULE: &str = "InvalidSchedule";

/// Asks for a round. Any value counts that the latest round didn't have when it started.
pub(crate) const RUN_ANNOTATION: &str = "netchecks.io/run-requested-at";

/// How long to wait for the logs of a probe that has finished.
pub(crate) const LOG_DEADLINE: i64 = 300;

/// How often to look at a running round, in case an event is missed.
const ROUND_REQUEUE: Duration = Duration::from_secs(60);

/// The longest wait between two looks at a matrix with nothing to do.
pub(crate) const IDLE_REQUEUE: Duration = Duration::from_secs(3600);

pub async fn reconcile(
    matrix: Arc<NetworkMatrix>,
    ctx: Arc<OperatorContext>,
) -> Result<Action, ReconcileError> {
    let guard = ctx.observability.start_reconcile();
    let result = reconcile_inner(&matrix.name_any(), &ctx).await;
    match &result {
        Ok(_) => guard.record_result("success", "Reconciled"),
        Err(_) => guard.record_result("error", "Error"),
    }
    match result {
        // The matrix changed in the meantime, which also triggers another reconcile.
        Err(ReconcileError::Kube(kube::Error::Api(err))) if err.reason == "Conflict" => {
            Ok(Action::requeue(Duration::from_secs(1)))
        }
        result => result,
    }
}

pub fn error_policy(
    matrix: Arc<NetworkMatrix>,
    error: &ReconcileError,
    _ctx: Arc<OperatorContext>,
) -> Action {
    tracing::warn!(name = %matrix.name_any(), %error, "NetworkMatrix reconcile error, will retry");
    Action::requeue(Duration::from_secs(30))
}

async fn reconcile_inner(name: &str, ctx: &OperatorContext) -> Result<Action, ReconcileError> {
    let client = &ctx.kube_client;
    let matrices: Api<NetworkMatrix> = Api::all(client.clone());
    // The status says whether to start a round, and the watch can be behind.
    let matrix = matrices.get_opt(name).await?;
    let Some(mut matrix) = matrix.filter(|matrix| matrix.meta().deletion_timestamp.is_none())
    else {
        return Ok(Action::await_change());
    };
    let uid = matrix.uid().unwrap_or_default();
    let now = Utc::now().trunc_subsecs(0);
    let hash = spec_hash(&matrix.spec);
    let mut status = matrix.status.clone().unwrap_or_default();
    let run_request = matrix.annotations().get(RUN_ANNOTATION).cloned();

    let schedule = match matrix.spec.schedule.as_deref().map(parse_schedule) {
        None => None,
        Some(Ok(schedule)) => Some(schedule),
        Some(Err(message)) => {
            let generation = matrix.meta().generation;
            status.observed_generation = generation;
            status.next_round_time = None;
            let ready = condition("Ready", "False", INVALID_SCHEDULE, message);
            set_condition(&mut status.conditions, ready, generation, now);
            write_status(&matrices, &mut matrix, status).await?;
            return Ok(Action::await_change());
        }
    };

    status
        .current_round
        .take_if(|round| round.spec_hash != hash);
    // This replaced the condition of the last round, so run another one.
    if status
        .conditions
        .iter()
        .any(|condition| condition.reason == INVALID_SCHEDULE)
    {
        status.last_round = None;
    }
    if status.current_round.is_none() {
        let request = run_request.as_deref();
        let due = next_round(&matrix.spec, schedule.as_ref(), &status, &hash, request);
        status.next_round_time = due.map(|due| due.max(now));
        if due.is_some_and(|due| due <= now) {
            tracing::info!(name, "starting a round");
            status.last_run_request = run_request.clone();
            status.current_round = Some(Round {
                start_time: now,
                completion_time: None,
                spec_hash: hash.clone(),
            });
        }
    }
    refresh_conditions(&mut status, &matrix, &hash, now);
    // This precedes the Jobs, which would otherwise be started again if it failed.
    write_status(&matrices, &mut matrix, status.clone()).await?;

    let jobs = list_jobs(ctx, name, &uid, &status).await?;
    let pods: Api<Pod> = Api::all(client.clone());
    let pods = if jobs.iter().any(is_finished) {
        let selector = format!("{MATRIX_LABEL}={name}");
        pods.list(&ListParams::default().labels(&selector))
            .await?
            .items
    } else {
        Vec::new()
    };

    let results = match &status.current_round {
        Some(round) => advance_round(ctx, &matrix, round, &jobs, &pods).await?,
        None => None,
    };
    // This can cause a pod to be deleted, so the results have to be recorded on the
    // Jobs before. It doesn't wait for the report, which may never be written.
    let reset = reset_labels(ctx, name, &jobs, &pods).await;

    if let (Some(round), Some(results)) = (status.current_round.clone(), results) {
        let cells = judge(&matrix.spec, &results);
        let summary = Summary::of(&cells);
        let generation = matrix.meta().generation;
        if let Err(err) = write_report(ctx, &matrix, &uid, &round, &cells, &summary).await {
            let ready = condition("Ready", "False", "ReportFailed", err.to_string());
            set_condition(&mut status.conditions, ready, generation, now);
            write_status(&matrices, &mut matrix, status).await?;
            return Err(err);
        }
        for condition in judge_conditions(&matrix.spec, &results, &cells) {
            set_condition(&mut status.conditions, condition, generation, now);
        }
        let missing = missing_workloads(ctx, &matrix.spec).await;
        set_condition(
            &mut status.conditions,
            sources_complete(missing),
            generation,
            now,
        );
        tracing::info!(name, ?summary, "finished a round");
        status.summary = Some(summary);
        status.current_round = None;
        status.last_round = Some(Round {
            completion_time: Some(now),
            ..round
        });
        let request = run_request.as_deref();
        let due = next_round(&matrix.spec, schedule.as_ref(), &status, &hash, request);
        status.next_round_time = due.map(|due| due.max(now));
        write_status(&matrices, &mut matrix, status.clone()).await?;
    }

    if let Err(err) = reset {
        tracing::warn!(%err, "failed to reset the labels of finished probe pods, will retry");
        return Ok(Action::requeue(Duration::from_secs(30)));
    }

    if status.current_round.is_some() {
        return Ok(Action::requeue(ROUND_REQUEUE));
    }
    Ok(Action::requeue(status.next_round_time.map_or(
        IDLE_REQUEUE,
        |due| {
            // A round is due at a full second, and not before it.
            let wait = (due - Utc::now()).to_std().unwrap_or_default();
            wait.min(IDLE_REQUEUE) + Duration::from_secs(1)
        },
    )))
}

pub(crate) fn parse_schedule(schedule: &str) -> Result<Cron, String> {
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(schedule)
        .map_err(|err| format!("spec.schedule \"{schedule}\" is invalid: {err}"))
}

/// When the next round should start, if there should be one.
///
/// Counts from the end of the last round, so rounds that take longer than the
/// interval of the schedule skip a start instead of running back to back.
fn next_round(
    spec: &NetworkMatrixSpec,
    schedule: Option<&Cron>,
    status: &NetworkMatrixStatus,
    hash: &str,
    run_request: Option<&str>,
) -> Option<DateTime<Utc>> {
    if spec.suspend {
        return None;
    }
    if run_request.is_some() && run_request != status.last_run_request.as_deref() {
        return Some(DateTime::UNIX_EPOCH);
    }
    let last_round = status.last_round.as_ref();
    let Some(last) = last_round.filter(|round| round.spec_hash == hash) else {
        return Some(DateTime::UNIX_EPOCH);
    };
    let from = last.completion_time.unwrap_or(last.start_time);
    schedule?.find_next_occurrence(&from, false).ok()
}

// ---------------------------------------------------------------------------
// Status
// ---------------------------------------------------------------------------

pub(crate) fn condition(
    kind: &str,
    status: &str,
    reason: &str,
    message: String,
) -> MatrixCondition {
    MatrixCondition {
        condition_type: kind.into(),
        status: status.into(),
        reason: reason.into(),
        message,
        last_transition_time: DateTime::UNIX_EPOCH,
        observed_generation: None,
    }
}

/// Add or replace a condition. Its time only changes along with its status.
pub(crate) fn set_condition(
    conditions: &mut Vec<MatrixCondition>,
    mut condition: MatrixCondition,
    generation: Option<i64>,
    now: DateTime<Utc>,
) {
    condition.observed_generation = generation;
    condition.last_transition_time = now;
    let existing = conditions
        .iter_mut()
        .find(|existing| existing.condition_type == condition.condition_type);
    match existing {
        Some(existing) => {
            if existing.status == condition.status {
                condition.last_transition_time = existing.last_transition_time;
            }
            *existing = condition;
        }
        None => conditions.push(condition),
    }
}

/// Make the conditions about the current spec.
///
/// They stay as they are if the last round was for the same sources and destinations.
fn refresh_conditions(
    status: &mut NetworkMatrixStatus,
    matrix: &NetworkMatrix,
    hash: &str,
    now: DateTime<Utc>,
) {
    let generation = matrix.meta().generation;
    status.observed_generation = generation;
    let last_round = status.last_round.as_ref();
    if last_round.is_some_and(|round| round.spec_hash == hash) {
        for condition in &mut status.conditions {
            condition.observed_generation = generation;
        }
        return;
    }
    status.summary = None;
    let (reason, message) = if status.current_round.is_some() {
        ("Progressing", "The first round for this spec is running.")
    } else {
        ("Suspended", "No round has run for this spec.")
    };
    for kind in ["Ready", "Verified", "UndeclaredAccess", "SourcesComplete"] {
        // Keep the reason why the report of the running round can't be written.
        let is_failing = status.conditions.iter().any(|existing| {
            existing.condition_type == kind
                && existing.reason == "ReportFailed"
                && existing.observed_generation == generation
        });
        if !is_failing {
            let unknown = condition(kind, "Unknown", reason, message.into());
            set_condition(&mut status.conditions, unknown, generation, now);
        }
    }
}

/// The conditions that follow from a round.
fn judge_conditions(
    spec: &NetworkMatrixSpec,
    results: &[SourceResult],
    cells: &[Cell],
) -> Vec<MatrixCondition> {
    let summary = Summary::of(cells);
    let failed: Vec<_> = spec
        .sources
        .iter()
        .zip(results)
        .filter_map(|(source, result)| match result {
            SourceResult::Error(message) => Some(format!("{}: {message}", source.name)),
            SourceResult::Observed(_) => None,
        })
        .collect();
    let ready = if failed.is_empty() {
        let message = "Every source has results from the last round.".into();
        condition("Ready", "True", "RoundComplete", message)
    } else {
        let message = format!(
            "{} of {} sources have no results. {}",
            failed.len(),
            results.len(),
            failed[..failed.len().min(3)].join(" ")
        );
        condition("Ready", "False", "SourcesFailed", message)
    };

    let unknown = cells.iter().filter(|cell| {
        let outcome = cell.observation.map(|observation| observation.outcome);
        cell.declared == Declared::Nothing && matches!(outcome, None | Some(Outcome::Inconclusive))
    });
    let undeclared = match (summary.warn, unknown.count()) {
        (0, 0) => condition(
            "UndeclaredAccess",
            "False",
            "NoneFound",
            "No source reached a destination without this being declared.".into(),
        ),
        (0, unknown) => condition(
            "UndeclaredAccess",
            "Unknown",
            "ChecksInconclusive",
            format!("{unknown} checks don't show whether a source can reach a destination."),
        ),
        (count, _) => condition(
            "UndeclaredAccess",
            "True",
            "AccessFound",
            format!("{count} checks reached a destination without this being declared."),
        ),
    };
    vec![ready, verified(cells), undeclared]
}

/// Whether everything that is declared was found to be true.
fn verified(cells: &[Cell]) -> MatrixCondition {
    let declared: Vec<_> = cells
        .iter()
        .filter(|cell| cell.declared != Declared::Nothing)
        .collect();
    let count = |result| declared.iter().filter(|cell| cell.result == result).count();
    let total = declared.len();
    let (failed, errors) = (count(CellResult::Fail), count(CellResult::Error));
    let unproven = declared.iter().filter(|c| c.unproven.is_some()).count();
    let (status, reason, message) = if failed > 0 {
        (
            "False",
            "ChecksFailed",
            format!("{failed} of {total} declared checks failed."),
        )
    } else if errors > 0 {
        (
            "Unknown",
            "ChecksInconclusive",
            format!("{errors} of {total} declared checks have no conclusive result."),
        )
    } else if total == 0 {
        (
            "Unknown",
            "NothingDeclared",
            "No destination has allowFrom, denyFrom or unlistedSources: Deny.".into(),
        )
    } else {
        let mut message = format!("All {total} declared checks passed.");
        if unproven > 0 {
            message += &format!(" {unproven} of them could have another cause.");
        }
        ("True", "ChecksPassed", message)
    };
    condition("Verified", status, reason, message)
}

/// Workloads in the namespaces of the sources that aren't a source, in order.
///
/// `unlistedSources` doesn't apply to them, and nothing else would show that.
async fn missing_workloads(
    ctx: &OperatorContext,
    spec: &NetworkMatrixSpec,
) -> Result<Vec<String>, kube::Error> {
    let namespaces: BTreeSet<_> = spec.sources.iter().map(|s| &s.namespace).collect();
    let mut missing = Vec::new();
    for namespace in namespaces {
        for workload in list_workloads(&ctx.kube_client, namespace).await? {
            let is_source = spec
                .sources
                .iter()
                .any(|source| source.namespace == *namespace && source.workload_ref == workload);
            if !is_source {
                missing.push(format!("{:?} {namespace}/{}", workload.kind, workload.name));
            }
        }
    }
    Ok(missing)
}

fn sources_complete(missing: Result<Vec<String>, kube::Error>) -> MatrixCondition {
    let (status, reason, message) = match missing {
        Err(err) => (
            "Unknown",
            "ListFailed",
            format!("The workloads could not be listed: {err}"),
        ),
        Ok(missing) if missing.is_empty() => (
            "True",
            "AllListed",
            "Every workload in the namespaces of the sources is a source.".into(),
        ),
        Ok(missing) => {
            const SHOWN: usize = 10;
            let mut names = missing[..missing.len().min(SHOWN)].join(", ");
            if missing.len() > SHOWN {
                names += &format!(" and {} more", missing.len() - SHOWN);
            }
            (
                "False",
                "WorkloadsMissing",
                format!(
                    "{} workloads in the namespaces of the sources aren't a source: {names}.",
                    missing.len()
                ),
            )
        }
    };
    condition("SourcesComplete", status, reason, message)
}

/// Write the status if it changed. Fails if the matrix did in the meantime.
async fn write_status(
    matrices: &Api<NetworkMatrix>,
    matrix: &mut NetworkMatrix,
    status: NetworkMatrixStatus,
) -> Result<(), ReconcileError> {
    if matrix.status.as_ref() == Some(&status) {
        return Ok(());
    }
    matrix.status = Some(status);
    // Contains the resource version, so this can't undo someone else's change.
    *matrix = matrices
        .replace_status(&matrix.name_any(), &PostParams::default(), matrix)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// The matrix's Jobs of the current and the last round. Deletes the others.
///
/// The Jobs of the last round stay so that the logs of their pods can be read.
async fn list_jobs(
    ctx: &OperatorContext,
    name: &str,
    uid: &str,
    status: &NetworkMatrixStatus,
) -> Result<Vec<Job>, ReconcileError> {
    let jobs: Api<Job> = Api::all(ctx.kube_client.clone());
    let selector = format!("{MATRIX_LABEL}={name}");
    let jobs = jobs.list(&ListParams::default().labels(&selector)).await?;
    let jobs = jobs_controlled_by(jobs.items, &[uid.to_string()]);

    let rounds: Vec<_> = [&status.current_round, &status.last_round]
        .into_iter()
        .flatten()
        .map(Round::id)
        .collect();
    let (keep, delete): (Vec<_>, Vec<_>) = jobs.into_iter().partition(|job| {
        let round = job.annotations().get(ROUND_ANNOTATION);
        round.is_some_and(|round| rounds.contains(round))
    });
    for job in delete {
        if job.metadata.deletion_timestamp.is_none() {
            delete_owned(&jobs_in_namespace_of(ctx, &job), &job).await?;
        }
    }
    Ok(keep)
}

fn jobs_in_namespace_of(ctx: &OperatorContext, job: &Job) -> Api<Job> {
    let namespace = job.namespace().unwrap_or_default();
    Api::namespaced(ctx.kube_client.clone(), &namespace)
}

/// Start the Jobs that are missing and collect the results of those that finished.
///
/// Returns the results in the order of the sources once there is one for each.
async fn advance_round(
    ctx: &OperatorContext,
    matrix: &NetworkMatrix,
    round: &Round,
    jobs: &[Job],
    pods: &[Pod],
) -> Result<Option<Vec<SourceResult>>, ReconcileError> {
    let mut results = Vec::new();
    for source in &matrix.spec.sources {
        let name = job_name(matrix, source, round);
        let job = jobs.iter().find(|job| {
            job.name_any() == name && job.namespace().as_deref() == Some(&source.namespace)
        });
        results.push(match job {
            Some(job) if is_finished(job) => {
                Some(result_of_job(ctx, job, pods, matrix.spec.destinations.len()).await?)
            }
            Some(_) => None,
            None => start_job(ctx, matrix, source, round)
                .await?
                .map(SourceResult::Error),
        });
    }
    Ok(results.into_iter().collect())
}

/// Read the result of a finished Job, and record it on the Job.
///
/// Its pod can be deleted before the other sources of the round have finished.
async fn result_of_job(
    ctx: &OperatorContext,
    job: &Job,
    pods: &[Pod],
    destinations: usize,
) -> Result<SourceResult, ReconcileError> {
    if let Some(result) = job.annotations().get(RESULT_ANNOTATION) {
        return Ok(serde_json::from_str(result)?);
    }

    let own_pods = pods_of_job(pods.to_vec(), job);
    let result = if job_has_condition(job, "Failed") {
        SourceResult::Error(describe_probe_failure(job, &own_pods))
    } else if let Some(pod) = latest_pod_in_phase(&own_pods, "Succeeded") {
        let namespace = job.namespace().unwrap_or_default();
        let pods: Api<Pod> = Api::namespaced(ctx.kube_client.clone(), &namespace);
        match read_probe_output(&pods, pod).await {
            Ok(output) => parse_probe_output(&output, destinations, name_resolution(job)),
            Err(err) if finished_before(job, Utc::now().timestamp() - LOG_DEADLINE) => {
                SourceResult::Error(err.to_string())
            }
            Err(err) => return Err(err),
        }
    } else {
        SourceResult::Error(format!(
            "The pod of probe job {} was deleted before its results were read.",
            job.name_any()
        ))
    };

    let mut updated = job.clone();
    updated.annotations_mut().insert(
        RESULT_ANNOTATION.to_string(),
        serde_json::to_string(&result)?,
    );
    jobs_in_namespace_of(ctx, job)
        .replace(&job.name_any(), &PostParams::default(), &updated)
        .await?;
    Ok(result)
}

fn name_resolution(job: &Job) -> NameResolution {
    let pod = job
        .spec
        .as_ref()
        .and_then(|spec| spec.template.spec.as_ref());
    pod.map(NameResolution::of).unwrap_or_default()
}

/// Whether a Job completed before a time in seconds since the epoch.
fn finished_before(job: &Job, time: i64) -> bool {
    let status = job.status.as_ref();
    let completion = status.and_then(|status| status.completion_time.as_ref());
    completion.is_some_and(|completion| completion.0.as_second() < time)
}

/// Start the probe of a source. Returns the reason if that isn't possible.
///
/// One source that can't be probed must not keep the others from being judged.
async fn start_job(
    ctx: &OperatorContext,
    matrix: &NetworkMatrix,
    source: &Source,
    round: &Round,
) -> Result<Option<String>, ReconcileError> {
    let client = &ctx.kube_client;
    let workload = source.workload_ref.pod_template(client, &source.namespace);
    let workload = match workload.await {
        Err(ReconcileError::WorkloadNotFound { kind, name }) => {
            return Ok(Some(format!(
                "{kind:?} {name} doesn't exist in namespace {}.",
                source.namespace
            )));
        }
        Err(ReconcileError::UnsupportedWorkload(message)) => {
            return Ok(Some(format!("Can't stand in for the workload: {message}.")));
        }
        result => result?,
    };
    let job = build_job(matrix, source, round, &ctx.config, &workload)?;
    let jobs: Api<Job> = Api::namespaced(client.clone(), &source.namespace);
    match create_owned(&jobs, "Job", &job).await {
        Ok(_) => Ok(None),
        // Refused by a quota or an admission policy, or the namespace is going away.
        Err(ReconcileError::Kube(kube::Error::Api(err)))
            if matches!(err.code, 400 | 403 | 404 | 422) =>
        {
            Ok(Some(format!(
                "The probe job was refused: {}",
                err.message.chars().take(500).collect::<String>()
            )))
        }
        result => result.map(|_| None),
    }
}

/// A name that the Job of the same source and round always gets, so that a round
/// can't have two of them.
fn job_name(matrix: &NetworkMatrix, source: &Source, round: &Round) -> String {
    let uid = matrix.uid().unwrap_or_default();
    let hash = short_hash(&format!("{uid}/{}/{}", source.name, round.id()));
    let name = format!("{}-{}", matrix.name_any().replace('.', "-"), source.name);
    // A Job's name is a label value on its pods, which has at most 63 characters.
    let name: String = name.chars().take(63 - 1 - hash.len()).collect();
    format!("{name}-{hash}")
}

fn build_job(
    matrix: &NetworkMatrix,
    source: &Source,
    round: &Round,
    config: &OperatorConfig,
    workload: &PodTemplateSpec,
) -> Result<Job, ReconcileError> {
    let name = matrix.name_any();
    let labels = probe_labels_for(MATRIX_LABEL, &name);
    let owner = matrix
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    let volume = Volume {
        name: "netcheck-rules".to_string(),
        downward_api: Some(DownwardAPIVolumeSource {
            items: Some(vec![DownwardAPIVolumeFile {
                path: "config.json".to_string(),
                field_ref: Some(ObjectFieldSelector {
                    field_path: format!("metadata.annotations['{CONFIG_ANNOTATION}']"),
                    ..Default::default()
                }),
                ..Default::default()
            }]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let volume_mount = VolumeMount {
        name: volume.name.clone(),
        mount_path: "/netcheck".to_string(),
        ..Default::default()
    };
    let command = ["netcheck", "run", "--config", "/netcheck/config.json"];
    let mut template = probe_pod_template(
        config,
        labels.clone(),
        command.map(String::from).to_vec(),
        vec![volume],
        vec![volume_mount],
    );
    copy_network_identity(workload, &mut template);
    protect_reserved_labels(&mut template, MATRIX_LABEL, &name);
    template
        .metadata
        .get_or_insert_default()
        .annotations
        .get_or_insert_default()
        .insert(
            CONFIG_ANNOTATION.to_string(),
            probe_config(&matrix.spec).to_string(),
        );

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(job_name(matrix, source, round)),
            namespace: Some(source.namespace.clone()),
            labels: Some(labels),
            annotations: Some(BTreeMap::from([
                (ROUND_ANNOTATION.to_string(), round.id()),
                (
                    WORKLOAD_ANNOTATION.to_string(),
                    format!(
                        "{:?}/{}",
                        source.workload_ref.kind, source.workload_ref.name
                    ),
                ),
            ])),
            owner_references: Some(vec![owner]),
            ..Default::default()
        },
        spec: Some(probe_job_spec(template, deadline(&matrix.spec, config))),
        ..Default::default()
    })
}

/// How long a probe can take, with room for destinations that all time out twice.
fn deadline(spec: &NetworkMatrixSpec, config: &OperatorConfig) -> i64 {
    let pod = &config.probe_pod;
    let timeouts = spec
        .destinations
        .iter()
        .map(|d| i64::from(d.timeout_seconds));
    let checks = 2 * timeouts.sum::<i64>();
    let waits = i64::from(pod.start_delay_seconds) + i64::from(pod.recheck_delay_seconds);
    let start = 300;
    (start + waits + checks).max(pod.active_deadline_seconds.get().into())
}

/// Take the workloads' labels off the pods of finished Jobs.
async fn reset_labels(
    ctx: &OperatorContext,
    name: &str,
    jobs: &[Job],
    pods: &[Pod],
) -> Result<(), ReconcileError> {
    let own_labels = probe_labels_for(MATRIX_LABEL, name);
    for job in jobs.iter().filter(|job| is_finished(job)) {
        let namespace = job.namespace().unwrap_or_default();
        let workload = job.annotations().get(WORKLOAD_ANNOTATION);
        let may_release = workload.is_some_and(|workload| !workload.starts_with("DaemonSet/"));
        let pods_api: Api<Pod> = Api::namespaced(ctx.kube_client.clone(), &namespace);
        reset_labels_of_job(&pods_api, job, pods, &own_labels, may_release).await?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// ClusterPolicyReport
// ---------------------------------------------------------------------------

async fn write_report(
    ctx: &OperatorContext,
    matrix: &NetworkMatrix,
    uid: &str,
    round: &Round,
    cells: &[Cell<'_>],
    summary: &Summary,
) -> Result<(), ReconcileError> {
    let name = matrix.name_any();
    let resource = ctx.cluster_policy_report_resource().await?;
    let owner = matrix
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;

    let mut labels = common_labels(&name);
    labels.extend([
        ("policy.kubernetes.io/engine".into(), "netcheck".into()),
        (MATRIX_LABEL.into(), name.clone()),
    ]);
    let mut report = DynamicObject::new(&name, resource);
    report.metadata = ObjectMeta {
        name: Some(name.clone()),
        labels: Some(labels),
        annotations: Some(BTreeMap::from([
            (ROUND_ANNOTATION.into(), round.id()),
            ("category".into(), "Network".into()),
            ("created-by".into(), "netcheck".into()),
        ])),
        owner_references: Some(vec![owner]),
        ..Default::default()
    };
    report.data = serde_json::json!({
        "results": report_results(&matrix.spec, cells),
        "summary": {
            "pass": summary.pass,
            "fail": summary.fail,
            "warn": summary.warn,
            "error": summary.error,
            "skip": summary.skip,
        },
    });

    let reports: Api<DynamicObject> = Api::all_with(ctx.kube_client.clone(), resource);
    write_owned(&reports, "ClusterPolicyReport", uid, &report, |existing| {
        existing.data["results"] = report.data["results"].clone();
        existing.data["summary"] = report.data["summary"].clone();
    })
    .await?;
    ctx.observability.record_policy_report_updated();
    Ok(())
}

/// The cells as results of a ClusterPolicyReport.
///
/// These have to stay small, because a matrix can have 1000 of them in one object.
fn report_results(spec: &NetworkMatrixSpec, cells: &[Cell]) -> Vec<serde_json::Value> {
    cells
        .iter()
        .map(|cell| {
            let source = spec.sources.iter().find(|s| s.name == cell.source);
            let is_tcp = spec
                .destinations
                .iter()
                .any(|d| d.name == cell.destination && d.tcp.is_some());
            let mut properties = BTreeMap::new();
            if cell.declared != Declared::Nothing {
                properties.insert("declared", serde_json::json!(cell.declared));
            }
            if let Some(source) = cell.proven_by {
                properties.insert("provenBy", source.into());
            }
            if let Some(reason) = &cell.unproven {
                properties.insert("unproven", reason.clone().into());
            }
            if let Some(observation) = cell.observation {
                properties.insert("outcome", serde_json::json!(observation.outcome));
                if let Some(code) = observation.status_code {
                    properties.insert("statusCode", code.to_string().into());
                }
                if let Some(attempts) = observation.attempts {
                    properties.insert("attempts", attempts.to_string().into());
                }
                if let Some(error) = &observation.error {
                    properties.insert("error", error.clone().into());
                }
            }
            let mut result = serde_json::json!({
                "source": "netchecks",
                "policy": cell.destination,
                "rule": cell.source,
                "category": if is_tcp { "tcp" } else { "http" },
                "result": cell.result,
                "message": cell.message,
                "properties": properties,
            });
            if let Some(source) = source {
                result["resources"] = serde_json::json!([{
                    "apiVersion": "apps/v1",
                    "kind": source.workload_ref.kind,
                    "namespace": source.namespace,
                    "name": source.workload_ref.name,
                }]);
            }
            if let Some(time) = cell.observation.and_then(|observation| observation.time) {
                result["timestamp"] = serde_json::json!({"seconds": time, "nanos": 0});
            }
            result
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::matrix::tests::{observed, spec};

    fn time(text: &str) -> DateTime<Utc> {
        text.parse().unwrap()
    }

    fn matrix() -> NetworkMatrix {
        let mut matrix = NetworkMatrix::new("shop.prod", spec());
        matrix.metadata.uid = Some("uid".into());
        matrix.metadata.generation = Some(1);
        matrix
    }

    fn round(hash: &str) -> Round {
        Round {
            start_time: time("2026-01-01T00:00:00Z"),
            completion_time: Some(time("2026-01-01T00:07:00Z")),
            spec_hash: hash.into(),
        }
    }

    fn after(last_round: Round) -> NetworkMatrixStatus {
        NetworkMatrixStatus {
            last_round: Some(last_round),
            ..Default::default()
        }
    }

    fn conditions(status: &NetworkMatrixStatus) -> Vec<(&str, &str, &str, Option<i64>)> {
        let conditions = status.conditions.iter();
        conditions
            .map(|c| {
                (
                    c.condition_type.as_str(),
                    c.status.as_str(),
                    c.reason.as_str(),
                    c.observed_generation,
                )
            })
            .collect()
    }

    #[test]
    fn a_round_starts_for_a_new_spec_and_then_on_schedule() {
        let mut spec = spec();
        let schedule = parse_schedule("*/5 * * * *").unwrap();
        let next = |spec: &NetworkMatrixSpec, schedule, status: &NetworkMatrixStatus| {
            next_round(spec, schedule, status, "current", None)
        };
        let immediately = Some(DateTime::UNIX_EPOCH);
        let done = after(round("current"));

        assert_eq!(next(&spec, None, &Default::default()), immediately);
        assert_eq!(next(&spec, None, &after(round("old"))), immediately);
        assert_eq!(next(&spec, None, &done), None);
        // The round took 7 minutes, so the start at 00:05 is skipped.
        assert_eq!(
            next(&spec, Some(&schedule), &done),
            Some(time("2026-01-01T00:10:00Z"))
        );

        spec.suspend = true;
        assert_eq!(next(&spec, Some(&schedule), &done), None);
        assert_eq!(next(&spec, None, &Default::default()), None);
    }

    #[test]
    fn a_request_starts_one_round() {
        let mut spec = spec();
        let mut status = after(round("current"));
        let next = |spec: &NetworkMatrixSpec, status: &NetworkMatrixStatus, request| {
            next_round(spec, None, status, "current", request)
        };
        assert!(next(&spec, &status, Some("1")).is_some());

        status.last_run_request = Some("1".into());
        assert_eq!(next(&spec, &status, Some("1")), None);
        assert_eq!(next(&spec, &status, None), None);
        assert!(next(&spec, &status, Some("2")).is_some());

        spec.suspend = true;
        assert_eq!(next(&spec, &status, Some("2")), None);
    }

    #[test]
    fn schedules_are_those_of_a_cron_job() {
        for schedule in ["*/15 * * * *", "@hourly", "0 3 * * MON-FRI", "0 0 1,15 * 0"] {
            assert!(parse_schedule(schedule).is_ok(), "{schedule}");
        }
        for schedule in [
            "",
            "hourly",
            "* * * * * *",
            "61 * * * *",
            "TZ=UTC 0 * * * *",
        ] {
            let error = parse_schedule(schedule).unwrap_err();
            assert!(error.contains("spec.schedule"), "{error}");
        }
        // Never happens
        let schedule = parse_schedule("0 0 30 2 *").unwrap();
        let status = after(round("current"));
        assert_eq!(
            next_round(&spec(), Some(&schedule), &status, "current", None),
            None
        );
    }

    #[test]
    fn job_names_are_unique_and_valid() {
        let mut matrix = matrix();
        matrix.metadata.name = Some("a.".repeat(31));
        let round_1 = round("hash");
        let round_2 = Round {
            start_time: time("2026-01-01T00:00:01Z"),
            ..round_1.clone()
        };
        let sources = &matrix.spec.sources;
        let names = [
            job_name(&matrix, &sources[0], &round_1),
            job_name(&matrix, &sources[1], &round_1),
            job_name(&matrix, &sources[0], &round_2),
        ];
        assert_ne!(names[0], names[1]);
        assert_ne!(names[0], names[2]);
        assert_eq!(names[0], job_name(&matrix, &sources[0], &round_1));
        for name in names {
            assert_eq!(name.len(), 63);
            assert!(!name.contains('.'));
        }
    }

    #[test]
    fn the_probe_stands_in_for_the_workload_without_its_token() {
        let matrix = matrix();
        let config = OperatorConfig::from_env();
        let workload: PodTemplateSpec = serde_json::from_value(json!({
            "metadata": {
                "labels": {
                    "app": "storefront",
                    "netchecks.io/matrix": "other",
                    "job-name": "other",
                },
                "annotations": {CONFIG_ANNOTATION: "{}"},
            },
            "spec": {
                "serviceAccountName": "storefront",
                "automountServiceAccountToken": true,
                "containers": [],
            },
        }))
        .unwrap();
        let source = &matrix.spec.sources[0];
        let job = build_job(&matrix, source, &round("hash"), &config, &workload).unwrap();

        assert_eq!(job.namespace().as_deref(), Some("shop"));
        assert_eq!(job.owner_references()[0].kind, "NetworkMatrix");
        assert_eq!(job.labels()[MATRIX_LABEL], "shop.prod");
        assert_eq!(
            job.annotations()[WORKLOAD_ANNOTATION],
            "Deployment/storefront"
        );

        let template = job.spec.unwrap().template;
        let metadata = template.metadata.unwrap();
        let labels = metadata.labels.unwrap();
        assert_eq!(labels["app"], "storefront");
        assert_eq!(labels[MATRIX_LABEL], "shop.prod");
        assert!(!labels.contains_key("job-name"));
        assert_eq!(
            metadata.annotations.unwrap()[CONFIG_ANNOTATION],
            probe_config(&matrix.spec).to_string()
        );
        let pod = template.spec.unwrap();
        assert_eq!(pod.service_account_name.as_deref(), Some("storefront"));
        assert_eq!(pod.automount_service_account_token, Some(false));
    }

    #[test]
    fn the_deadline_allows_for_every_destination_to_time_out_twice() {
        let config = OperatorConfig::from_env();
        let mut spec = spec();
        assert_eq!(deadline(&spec, &config), 900);
        spec.destinations[0].timeout_seconds = 600;
        assert_eq!(deadline(&spec, &config), 300 + 5 + 10 + 2 * 609);
    }

    #[test]
    fn conditions_of_a_round_only_count_for_its_spec() {
        let mut matrix = matrix();
        let mut status = after(round("current"));
        let results = [
            observed(&[Outcome::Reached, Outcome::Blocked]),
            observed(&[Outcome::Blocked, Outcome::Blocked]),
        ];
        let cells = judge(&matrix.spec, &results);
        let summary = Summary::of(&cells);
        let start = time("2026-01-01T00:00:00Z");
        for condition in judge_conditions(&matrix.spec, &results, &cells) {
            set_condition(&mut status.conditions, condition, Some(1), start);
        }
        status.summary = Some(summary);

        // Such as a new schedule
        matrix.metadata.generation = Some(2);
        let later = time("2026-01-02T00:00:00Z");
        refresh_conditions(&mut status, &matrix, "current", later);
        assert_eq!(
            conditions(&status),
            [
                ("Ready", "True", "RoundComplete", Some(2)),
                ("Verified", "Unknown", "NothingDeclared", Some(2)),
                ("UndeclaredAccess", "True", "AccessFound", Some(2)),
            ]
        );
        assert_eq!(status.conditions[0].last_transition_time, start);
        assert!(status.summary.is_some());

        matrix.metadata.generation = Some(3);
        refresh_conditions(&mut status, &matrix, "new", later);
        assert_eq!(
            conditions(&status),
            [
                ("Ready", "Unknown", "Suspended", Some(3)),
                ("Verified", "Unknown", "Suspended", Some(3)),
                ("UndeclaredAccess", "Unknown", "Suspended", Some(3)),
                ("SourcesComplete", "Unknown", "Suspended", Some(3)),
            ]
        );
        assert_eq!(status.conditions[0].last_transition_time, later);
        assert!(status.summary.is_none());
        status.current_round = Some(round("new"));
        refresh_conditions(&mut status, &matrix, "new", later);
        assert_eq!(status.conditions[0].reason, "Progressing");
    }

    #[test]
    fn missing_results_do_not_count_as_no_access() {
        let spec = spec();
        let failed = SourceResult::Error("no such workload".into());
        let conditions = |second| {
            let results = [failed.clone(), observed(&[Outcome::Blocked, second])];
            let cells = judge(&spec, &results);
            judge_conditions(&spec, &results, &cells)
                .into_iter()
                .map(|condition| condition.status)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            conditions(Outcome::Blocked),
            ["False", "Unknown", "Unknown"]
        );
        assert_eq!(conditions(Outcome::Reached), ["False", "Unknown", "True"]);
    }

    #[test]
    fn inconclusive_checks_do_not_rule_out_undeclared_access() {
        let mut spec = spec();
        let status = |spec: &NetworkMatrixSpec, outcome| {
            let results = [
                observed(&[outcome, Outcome::Blocked]),
                observed(&[Outcome::Blocked, Outcome::Blocked]),
            ];
            let conditions = judge_conditions(spec, &results, &judge(spec, &results));
            let undeclared = conditions
                .into_iter()
                .find(|condition| condition.condition_type == "UndeclaredAccess");
            undeclared.unwrap().status
        };
        assert_eq!(status(&spec, Outcome::Blocked), "False");
        assert_eq!(status(&spec, Outcome::Inconclusive), "Unknown");
        assert_eq!(status(&spec, Outcome::Reached), "True");

        // `Verified` covers access that is declared.
        spec.destinations[0].deny_from = vec!["storefront".into()];
        assert_eq!(status(&spec, Outcome::Inconclusive), "False");
    }

    #[test]
    fn verified_is_about_declared_access_only() {
        let mut spec = spec();
        spec.destinations[0].allow_from = vec!["orders".into()];
        let status = |storefront: SourceResult, orders| {
            let results = [storefront, observed(&[orders, Outcome::Blocked])];
            let condition = verified(&judge(&spec, &results));
            (condition.status, condition.reason)
        };
        let expected = |status: &str, reason: &str| (status.into(), reason.into());
        // The storefront isn't listed, so it makes no difference.
        for storefront in [
            SourceResult::Error("no such workload".into()),
            observed(&[Outcome::Reached, Outcome::Reached]),
        ] {
            assert_eq!(
                status(storefront.clone(), Outcome::Reached),
                expected("True", "ChecksPassed")
            );
            assert_eq!(
                status(storefront, Outcome::Blocked),
                expected("False", "ChecksFailed")
            );
        }

        spec.destinations[0].unlisted_sources = crate::matrix::UnlistedSources::Deny;
        let results = [
            SourceResult::Error("no such workload".into()),
            observed(&[Outcome::Reached, Outcome::Blocked]),
        ];
        let condition = verified(&judge(&spec, &results));
        assert_eq!(condition.reason, "ChecksInconclusive");
    }

    #[test]
    fn workloads_that_are_not_a_source_are_named() {
        assert_eq!(sources_complete(Ok(vec![])).status, "True");
        let missing = (0..12).map(|i| format!("Deployment shop/{i}")).collect();
        let condition = sources_complete(Ok(missing));
        assert_eq!(condition.status, "False");
        assert!(
            condition.message.starts_with("12 workloads")
                && condition.message.ends_with("Deployment shop/9 and 2 more."),
            "{}",
            condition.message
        );
    }

    #[test]
    fn a_full_report_fits_in_one_object() {
        let name = |prefix: &str, i: usize, length| format!("{prefix}{i:0>width$}", width = length);
        let mut spec = spec();
        let (source, destination) = (spec.sources[0].clone(), spec.destinations[0].clone());
        spec.sources = (0..50)
            .map(|i| Source {
                name: name("s", i, 30),
                namespace: name("n", i, 30),
                ..source.clone()
            })
            .collect();
        spec.destinations = (0..20)
            .map(|i| crate::matrix::Destination {
                name: name("d", i, 30),
                ..destination.clone()
            })
            .collect();
        let mut result = observed(&[Outcome::Inconclusive; 20]);
        if let SourceResult::Observed(observations) = &mut result {
            for observation in &mut observations.destinations {
                observation.error = Some("e".repeat(100));
            }
        }
        let results = vec![result; 50];
        let report = report_results(&spec, &judge(&spec, &results));
        assert_eq!(report.len(), 1000);
        // etcd's default limit is 1.5 MiB, and the API server adds field ownership.
        let size = json!(report).to_string().len();
        assert!(size < 1_000_000, "{size}");
    }
}
