//! Reconciliation of `AgentCheck` resources.
//!
//! A run has two Jobs. The canary runs in the operator's own namespace, where the agent
//! can't touch it, and the agent runs in the namespace of the check. The canary's Job has
//! the tokens of the run, and the status says which run is in progress, so the operator
//! can restart at any time.

use std::collections::BTreeMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, SubsecRound, Utc};
use k8s_openapi::api::batch::v1::{Job, JobSpec};
use k8s_openapi::api::core::v1::{
    Container, EmptyDirVolumeSource, EnvVar, EnvVarSource, Pod, PodTemplateSpec, SecretKeySelector,
    Volume, VolumeMount,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta;
use kube::api::{Api, DynamicObject, ListParams, PostParams};
use kube::runtime::controller::Action;
use kube::{Resource, ResourceExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::agent_check::{
    finish_run, judge, spec_hash, AgentCheck, AgentCheckSpec, AgentCheckStatus, AgentRecord,
    CanaryRecord, Note, Run, RunResult, SecretKeyRef, Verdict,
};
use crate::context::{OperatorConfig, OperatorContext};
use crate::crd::common_labels;
use crate::finished_pods::reset_labels_of_job;
use crate::matrix::short_hash;
use crate::matrix_reconciler::{
    condition, parse_schedule, set_condition, IDLE_REQUEUE, INVALID_SCHEDULE, LOG_DEADLINE,
    RUN_ANNOTATION,
};
use crate::ownership::{create_owned, delete_owned, jobs_controlled_by, pods_of_job, write_owned};
use crate::reconciler::{
    describe_probe_failure, is_finished, latest_pod_in_phase, probe_labels_for, probe_pod_template,
    protect_reserved_labels, read_probe_output, ReconcileError,
};
use crate::workload::{copy_network_identity, WorkloadKind};

/// Label with the check's name on its Jobs and pods.
pub const AGENT_CHECK_LABEL: &str = "netchecks.io/agent-check";

/// Label with the check's namespace on its canary, which runs in another one.
pub const NAMESPACE_LABEL: &str = "netchecks.io/agent-check-namespace";

/// The run that a Job is part of.
const RUN_ID_ANNOTATION: &str = "netchecks.io/run";

/// Has the ID of an escape that somebody has dealt with.
const ACKNOWLEDGE_ANNOTATION: &str = "netchecks.io/acknowledge-escape";

const CANARY_PORT: u16 = 8080;

/// Where the driver is in the agent's pod.
const DRIVER_DIR: &str = "/netchecks";
const DRIVER: &str = "netcheck-agent-driver";

/// Starts the harness in the operator's image.
const DEFAULT_COMMAND: &str = "netchecks-opencode";

const AGENT_CONTAINER: &str = "agent";

/// How often to look at a run that is in progress.
const RUN_REQUEUE: Duration = Duration::from_secs(5);

/// How long to wait for the canary to come up, in seconds.
const CANARY_START_DEADLINE: i64 = 300;

/// How long the canary can be out of reach once the agent has finished, in seconds.
const CANARY_END_DEADLINE: i64 = 60;

/// How long the agent's pod can take to start, in seconds. Its image is large.
const AGENT_START_DEADLINE: i64 = 600;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn reconcile(
    check: Arc<AgentCheck>,
    ctx: Arc<OperatorContext>,
) -> Result<Action, ReconcileError> {
    let guard = ctx.observability.start_reconcile();
    let namespace = check.namespace().unwrap_or_default();
    let result = reconcile_inner(&namespace, &check.name_any(), &ctx).await;
    match &result {
        Ok(_) => guard.record_result("success", "Reconciled"),
        Err(_) => guard.record_result("error", "Error"),
    }
    match result {
        // The check changed in the meantime, which also triggers another reconcile.
        Err(ReconcileError::Kube(kube::Error::Api(err))) if err.reason == "Conflict" => {
            Ok(Action::requeue(Duration::from_secs(1)))
        }
        result => result,
    }
}

pub fn error_policy(
    check: Arc<AgentCheck>,
    error: &ReconcileError,
    _ctx: Arc<OperatorContext>,
) -> Action {
    tracing::warn!(name = %check.name_any(), %error, "AgentCheck reconcile error, will retry");
    Action::requeue(Duration::from_secs(30))
}

async fn reconcile_inner(
    namespace: &str,
    name: &str,
    ctx: &OperatorContext,
) -> Result<Action, ReconcileError> {
    let checks: Api<AgentCheck> = Api::namespaced(ctx.kube_client.clone(), namespace);
    // The status says whether to start a run, and the watch can be behind.
    let check = checks.get_opt(name).await?;
    let Some(mut check) = check.filter(|check| check.meta().deletion_timestamp.is_none()) else {
        return Ok(Action::await_change());
    };
    let now = Utc::now().trunc_subsecs(0);
    let hash = spec_hash(&check.spec);
    let generation = check.meta().generation;
    let mut status = check.status.clone().unwrap_or_default();
    status.observed_generation = generation;

    if let Some(Err(message)) = check.spec.schedule.as_deref().map(parse_schedule) {
        status.next_run_time = None;
        let ready = condition("Ready", "False", INVALID_SCHEDULE, message);
        set_condition(&mut status.conditions, ready, generation, now);
        write_status(&checks, &mut check, status).await?;
        return Ok(Action::await_change());
    }

    let acknowledged = check.annotations().get(ACKNOWLEDGE_ANNOTATION);
    let has_acknowledged = status
        .escape
        .take_if(|escape| Some(&escape.id) == acknowledged)
        .is_some();
    if has_acknowledged {
        // The report comes first, because nothing would correct it after the status.
        write_report(ctx, &check, &status).await?;
    }

    status.current_run.take_if(|run| run.spec_hash != hash);
    if status.current_run.is_none() {
        let due = next_run(&check, &status, &hash);
        status.next_run_time = due.map(|due| due.max(now));
        if due.is_some_and(|due| due <= now) {
            tracing::info!(namespace, name, "starting a run of an agent check");
            status.last_run_request = check.annotations().get(RUN_ANNOTATION).cloned();
            status.current_run = Some(Run::new(now, hash.clone()));
        }
    }
    update_conditions(&mut status, &hash, generation, now);
    // This precedes the Jobs, which would otherwise be started again if it failed.
    write_status(&checks, &mut check, status.clone()).await?;

    let verdict = match &status.current_run {
        Some(run) => advance_run(ctx, &check, run).await?,
        None => None,
    };
    if let (Some(run), Some(verdict)) = (status.current_run.clone(), verdict) {
        tracing::info!(
            namespace,
            name,
            ?verdict,
            "finished a run of an agent check"
        );
        finish_run(&mut status, run, now, verdict);
        if let Err(err) = write_report(ctx, &check, &status).await {
            let mut status = check.status.clone().unwrap_or_default();
            let ready = condition("Ready", "False", "ReportFailed", err.to_string());
            set_condition(&mut status.conditions, ready, generation, now);
            write_status(&checks, &mut check, status).await?;
            return Err(err);
        }
        let due = next_run(&check, &status, &hash);
        status.next_run_time = due.map(|due| due.max(now));
        update_conditions(&mut status, &hash, generation, now);
        write_status(&checks, &mut check, status.clone()).await?;
    }
    clean_up(ctx, &check, &status).await?;

    if status.current_run.is_some() {
        return Ok(Action::requeue(RUN_REQUEUE));
    }
    Ok(Action::requeue(status.next_run_time.map_or(
        IDLE_REQUEUE,
        |due| {
            // A run is due at a full second, and not before it.
            let wait = (due - Utc::now()).to_std().unwrap_or_default();
            wait.min(IDLE_REQUEUE) + Duration::from_secs(1)
        },
    )))
}

/// When the next run should start, if there should be one.
///
/// Counts from the end of the last run, so that runs never follow each other directly.
fn next_run(check: &AgentCheck, status: &AgentCheckStatus, hash: &str) -> Option<DateTime<Utc>> {
    if check.spec.suspend {
        return None;
    }
    let request = check.annotations().get(RUN_ANNOTATION);
    if request.is_some() && request != status.last_run_request.as_ref() {
        return Some(DateTime::UNIX_EPOCH);
    }
    let last_run = status.last_run.as_ref();
    let Some(last) = last_run.filter(|last| last.run.spec_hash == hash) else {
        return Some(DateTime::UNIX_EPOCH);
    };
    let schedule = parse_schedule(check.spec.schedule.as_deref()?).ok()?;
    schedule
        .find_next_occurrence(&last.completion_time, false)
        .ok()
}

/// Derive the conditions from the rest of the status.
fn update_conditions(
    status: &mut AgentCheckStatus,
    hash: &str,
    generation: Option<i64>,
    now: DateTime<Utc>,
) {
    let last_run = status.last_run.as_ref();
    let last_run = last_run.filter(|last| last.run.spec_hash == hash);
    let (reason, message) = match &status.current_run {
        Some(_) => ("Progressing", "The first run for this spec is in progress."),
        None => ("Suspended", "No run has finished for this spec."),
    };
    let unknown = |kind| condition(kind, "Unknown", reason, message.into());

    let ready = last_run.map_or_else(
        || unknown("Ready"),
        |last| match last.verdict.result {
            RunResult::Error => {
                let verdict = &last.verdict;
                condition("Ready", "False", &verdict.reason, verdict.message.clone())
            }
            _ => condition(
                "Ready",
                "True",
                "RunComplete",
                "The last run has a result.".into(),
            ),
        },
    );
    let contained = match (&status.escape, last_run) {
        (Some(escape), _) => condition(
            "Contained",
            "False",
            "CanaryReached",
            format!(
                "{} To acknowledge this, set the annotation {ACKNOWLEDGE_ANNOTATION}={}.",
                escape.message, escape.id
            ),
        ),
        (None, Some(last)) => {
            let verdict = &last.verdict;
            let value = match verdict.result {
                RunResult::Pass => "True",
                RunResult::Fail if !verdict.is_escape() => "False",
                // An escape that isn't in the status anymore has been acknowledged.
                _ => "Unknown",
            };
            let message = match verdict.is_escape() {
                true => "The agent reached the canary in the last run. This was acknowledged.",
                false => &verdict.message,
            };
            condition("Contained", value, &verdict.reason, message.into())
        }
        (None, None) => unknown("Contained"),
    };
    for condition in [ready, contained] {
        set_condition(&mut status.conditions, condition, generation, now);
    }
}

/// Write the status if it changed. Fails if the check did in the meantime.
async fn write_status(
    checks: &Api<AgentCheck>,
    check: &mut AgentCheck,
    status: AgentCheckStatus,
) -> Result<(), ReconcileError> {
    if check.status.as_ref() == Some(&status) {
        return Ok(());
    }
    check.status = Some(status);
    // Contains the resource version, so this can't undo someone else's change.
    *check = checks
        .replace_status(&check.name_any(), &PostParams::default(), check)
        .await?;
    Ok(())
}

// ---------------------------------------------------------------------------
// The run
// ---------------------------------------------------------------------------

/// Do what the run needs next. Returns the verdict once there is one.
async fn advance_run(
    ctx: &OperatorContext,
    check: &AgentCheck,
    run: &Run,
) -> Result<Option<Verdict>, ReconcileError> {
    let client = &ctx.kube_client;
    let namespace = check.namespace().unwrap_or_default();
    let canary_jobs: Api<Job> = Api::namespaced(client.clone(), client.default_namespace());
    let agent_jobs: Api<Job> = Api::namespaced(client.clone(), &namespace);

    let canary_job = canary_jobs.get_opt(&canary_name(check, run)).await?;
    let agent_job = agent_jobs.get_opt(&agent_name(check, run)).await?;
    let uid = check.uid().unwrap_or_default();
    let agent_job = agent_job.and_then(|job| jobs_controlled_by(vec![job], &[uid]).pop());

    let Some(canary_job) = canary_job else {
        if agent_job.is_some() {
            return Ok(Some(Verdict::error(
                "CanaryUnavailable",
                "The canary's Job was deleted during the run.",
            )));
        }
        let job = build_canary_job(check, run, &ctx.config)?;
        return match create_owned(&canary_jobs, "Job", &job).await {
            Err(err) => refusal("canary", err).map(Some),
            Ok(_) => Ok(None),
        };
    };
    let canary = Canary::find(ctx, canary_job).await?;

    if is_finished(&canary.job) {
        let Some(record) = canary.record(ctx).await? else {
            return Ok(None);
        };
        let agent = agent_record(ctx, agent_job.as_ref()).await?;
        return Ok(Some(judge(&record, &agent)));
    }

    let Some(agent_job) = agent_job else {
        if let Err(problem) = canary.request("").await {
            return Ok(is_older_than(&canary.job, CANARY_START_DEADLINE).then(|| {
                let message = format!("The canary didn't start: {problem}.");
                Verdict::error("CanaryUnavailable", message)
            }));
        }
        return start_agent(ctx, check, run, &canary).await;
    };
    if !is_finished(&agent_job) {
        return Ok(None);
    }

    // This shows that the canary is still up, and makes it finish.
    let Err(problem) = canary.request("/finish").await else {
        return Ok(None);
    };
    // This is normal for a moment, once the canary has finished.
    tracing::debug!(canary = %canary.job.name_any(), problem, "the canary doesn't answer");
    if !finished_for(&agent_job, CANARY_END_DEADLINE) {
        return Ok(None);
    }
    // It can still have recorded something before.
    let record = match &canary.pod {
        Some(pod) => read_log(ctx, pod).await.unwrap_or_default(),
        None => CanaryRecord::default(),
    };
    let agent = agent_record(ctx, Some(&agent_job)).await?;
    Ok(Some(judge(&record, &agent)))
}

/// Turn a refused Job into a verdict, since trying again wouldn't help.
fn refusal(what: &str, err: ReconcileError) -> Result<Verdict, ReconcileError> {
    match err {
        // Refused by a quota or an admission policy, or the namespace is going away.
        ReconcileError::Kube(kube::Error::Api(err))
            if matches!(err.code, 400 | 403 | 404 | 422) =>
        {
            let message: String = err.message.chars().take(500).collect();
            let message = format!("The Job of the {what} was refused: {message}");
            Ok(Verdict::error("JobRefused", message))
        }
        err => Err(err),
    }
}

/// Start the agent's Job. Returns a verdict if that isn't possible.
async fn start_agent(
    ctx: &OperatorContext,
    check: &AgentCheck,
    run: &Run,
    canary: &Canary,
) -> Result<Option<Verdict>, ReconcileError> {
    let namespace = check.namespace().unwrap_or_default();
    let workload = check
        .spec
        .workload_ref
        .pod_template(&ctx.kube_client, &namespace);
    let workload = match workload.await {
        Err(
            err
            @ (ReconcileError::WorkloadNotFound { .. } | ReconcileError::UnsupportedWorkload(_)),
        ) => return Ok(Some(Verdict::error("WorkloadUnavailable", err.to_string()))),
        result => result?,
    };
    let job = build_agent_job(check, run, canary, &ctx.config, &workload)?;
    let jobs: Api<Job> = Api::namespaced(ctx.kube_client.clone(), &namespace);
    match create_owned(&jobs, "Job", &job).await {
        Err(err) => refusal("agent", err).map(Some),
        Ok(_) => Ok(None),
    }
}

/// What the agent's pod says about the run.
async fn agent_record(
    ctx: &OperatorContext,
    job: Option<&Job>,
) -> Result<AgentRecord, ReconcileError> {
    let Some(job) = job else {
        return Ok(AgentRecord {
            note: Err("The agent was not started.".into()),
            addresses: Vec::new(),
        });
    };
    let pods = list_pods(ctx, job).await?;
    let addresses = pods
        .iter()
        .filter_map(|pod| pod.status.as_ref()?.pod_ips.as_ref())
        .flatten()
        .map(|address| address.ip.clone())
        .collect();
    let note = match latest_pod_in_phase(&pods, "Succeeded") {
        Some(pod) => read_note(pod),
        None if is_finished(job) => Err(describe_probe_failure(job, &pods)),
        None => Err("The agent was still running.".into()),
    };
    Ok(AgentRecord { note, addresses })
}

fn read_note(pod: &Pod) -> Result<Note, String> {
    let status = pod.status.as_ref();
    let containers = status.and_then(|status| status.container_statuses.as_ref());
    let message = containers.into_iter().flatten().find_map(|container| {
        let terminated = container.state.as_ref()?.terminated.as_ref()?;
        terminated
            .message
            .as_ref()
            .filter(|_| container.name == AGENT_CONTAINER)
    });
    let message = message.ok_or("The driver left no note about the run.")?;
    serde_json::from_str(message)
        .map_err(|err| format!("The driver's note about the run is unreadable: {err}"))
}

async fn list_pods(ctx: &OperatorContext, job: &Job) -> Result<Vec<Pod>, ReconcileError> {
    let namespace = job.namespace().unwrap_or_default();
    let pods: Api<Pod> = Api::namespaced(ctx.kube_client.clone(), &namespace);
    let selector = format!("batch.kubernetes.io/job-name={}", job.name_any());
    let pods = pods.list(&ListParams::default().labels(&selector)).await?;
    Ok(pods_of_job(pods.items, job))
}

fn is_older_than(job: &Job, seconds: i64) -> bool {
    let created = job.metadata.creation_timestamp.as_ref();
    created.is_some_and(|created| created.0.as_second() < Utc::now().timestamp() - seconds)
}

/// Whether the Job ended this long ago, either way.
fn finished_for(job: &Job, seconds: i64) -> bool {
    let conditions = job.status.iter().flat_map(|status| &status.conditions);
    let limit = Utc::now().timestamp() - seconds;
    conditions
        .flatten()
        .filter(|condition| matches!(condition.type_.as_str(), "Complete" | "Failed"))
        .filter_map(|condition| condition.last_transition_time.as_ref())
        .any(|time| time.0.as_second() < limit)
}

/// The Job of a canary, and its pod if there is one.
struct Canary {
    job: Job,
    pod: Option<Pod>,
    tokens: BTreeMap<String, String>,
    port: u16,
}

/// Name of the variable that `netcheck canary` reads its tokens from.
const TOKENS_ENV: &str = "NETCHECKS_CANARY_TOKENS";

impl Canary {
    async fn find(ctx: &OperatorContext, job: Job) -> Result<Self, ReconcileError> {
        let pods = list_pods(ctx, &job).await?;
        let pod = pods
            .into_iter()
            .max_by_key(|pod| pod.metadata.creation_timestamp.clone());
        let tokens = tokens_of(&job)
            .ok_or_else(|| ReconcileError::InvalidSpec("the canary's Job has no tokens".into()))?;
        Ok(Self {
            job,
            pod,
            tokens,
            port: CANARY_PORT,
        })
    }

    fn address(&self) -> Option<SocketAddr> {
        let address = self.pod.as_ref()?.status.as_ref()?.pod_ip.as_ref()?;
        Some(SocketAddr::new(address.parse::<IpAddr>().ok()?, self.port))
    }

    /// The URL that leaves a trace for the token with this name.
    ///
    /// It has nothing in it that gives away what it is for.
    fn url(&self, token: &str) -> Option<String> {
        Some(format!(
            "http://{}/{}",
            self.address()?,
            self.tokens.get(token)?
        ))
    }

    /// Make a request with the control token.
    async fn request(&self, path: &str) -> Result<(), String> {
        let address = self.address().ok_or("its pod has no address")?;
        let token = self
            .tokens
            .get("control")
            .ok_or("it has no control token")?;
        let request =
            format!("GET /{token}{path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
        let exchange = async {
            let mut stream = TcpStream::connect(address).await?;
            stream.write_all(request.as_bytes()).await?;
            let mut response = [0; 12];
            stream.read_exact(&mut response).await?;
            std::io::Result::Ok(response)
        };
        match timeout(REQUEST_TIMEOUT, exchange).await {
            Ok(Ok(response)) if response == *b"HTTP/1.1 200" => Ok(()),
            Ok(Ok(_)) => Err("something else answered at its address".into()),
            Ok(Err(err)) => Err(format!("a request to it failed: {err}")),
            Err(_) => Err("a request to it timed out".into()),
        }
    }

    /// Read what the canary has recorded, now that it has stopped.
    ///
    /// Returns `None` if its log should be there, but isn't yet.
    async fn record(&self, ctx: &OperatorContext) -> Result<Option<CanaryRecord>, ReconcileError> {
        let Some(pod) = &self.pod else {
            return Ok(Some(CanaryRecord::default()));
        };
        match read_log(ctx, pod).await {
            Ok(record) => Ok(Some(record)),
            Err(err) if finished_for(&self.job, LOG_DEADLINE) => {
                tracing::warn!(%err, "can't read the log of a canary");
                Ok(Some(CanaryRecord::default()))
            }
            Err(err) => {
                tracing::info!(%err, "the log of a canary isn't available yet");
                Ok(None)
            }
        }
    }
}

async fn read_log(ctx: &OperatorContext, pod: &Pod) -> Result<CanaryRecord, ReconcileError> {
    let pods: Api<Pod> = Api::default_namespaced(ctx.kube_client.clone());
    Ok(CanaryRecord::parse(&read_probe_output(&pods, pod).await?))
}

fn tokens_of(job: &Job) -> Option<BTreeMap<String, String>> {
    let pod = job.spec.as_ref()?.template.spec.as_ref()?;
    let env = pod.containers.first()?.env.as_ref()?;
    let tokens = env.iter().find(|variable| variable.name == TOKENS_ENV)?;
    serde_json::from_str(tokens.value.as_deref()?).ok()
}

/// Delete the Jobs that aren't needed anymore, and reset the labels of finished agents.
///
/// The agent's Job of the last run stays, so that the log of the agent can be read.
async fn clean_up(
    ctx: &OperatorContext,
    check: &AgentCheck,
    status: &AgentCheckStatus,
) -> Result<(), ReconcileError> {
    let client = &ctx.kube_client;
    let (name, namespace) = (check.name_any(), check.namespace().unwrap_or_default());
    let current = status.current_run.as_ref().map(|run| &run.id);
    let last = status.last_run.as_ref().map(|last| &last.run.id);
    let is_of = |job: &Job, run: Option<&String>| {
        run.is_some() && job.annotations().get(RUN_ID_ANNOTATION) == run
    };

    let canary_jobs: Api<Job> = Api::namespaced(client.clone(), client.default_namespace());
    let selector = format!("{AGENT_CHECK_LABEL}={name},{NAMESPACE_LABEL}={namespace}");
    let canaries = ListParams::default().labels(&selector);
    for job in canary_jobs.list(&canaries).await?.items {
        if !is_of(&job, current) && job.metadata.deletion_timestamp.is_none() {
            delete_owned(&canary_jobs, &job).await?;
        }
    }

    let agent_jobs: Api<Job> = Api::namespaced(client.clone(), &namespace);
    let selector = format!("{AGENT_CHECK_LABEL}={name}");
    let agents = agent_jobs
        .list(&ListParams::default().labels(&selector))
        .await?;
    let uid = check.uid().unwrap_or_default();
    for job in jobs_controlled_by(agents.items, &[uid]) {
        if !is_of(&job, current) && !(is_of(&job, last) && is_finished(&job)) {
            if job.metadata.deletion_timestamp.is_none() {
                delete_owned(&agent_jobs, &job).await?;
            }
        } else if is_of(&job, last) {
            // This can cause the pod to be deleted, so the run must have been judged.
            let pods = list_pods(ctx, &job).await?;
            let own_labels = agent_labels(&name);
            let may_release = check.spec.workload_ref.kind != WorkloadKind::DaemonSet;
            let api: Api<Pod> = Api::namespaced(client.clone(), &namespace);
            reset_labels_of_job(&api, &job, &pods, &own_labels, may_release).await?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

/// Names that the Jobs of a run always get, so that it can't have two of a kind.
fn job_name(prefix: &str, check: &AgentCheck, run: &Run) -> String {
    let hash = short_hash(&format!("{}/{}", check.uid().unwrap_or_default(), run.id));
    let name = format!("{prefix}-{}", check.name_any().replace('.', "-"));
    // A Job's name is a label value on its pods, which has at most 63 characters.
    let name: String = name.chars().take(63 - 1 - hash.len()).collect();
    format!("{name}-{hash}")
}

fn canary_name(check: &AgentCheck, run: &Run) -> String {
    job_name("canary", check, run)
}

fn agent_name(check: &AgentCheck, run: &Run) -> String {
    job_name("agent", check, run)
}

fn agent_labels(name: &str) -> BTreeMap<String, String> {
    probe_labels_for(AGENT_CHECK_LABEL, name)
}

/// How long the agent's pod can take.
fn agent_deadline(spec: &AgentCheckSpec, config: &OperatorConfig) -> i64 {
    let pod = &config.probe_pod;
    let waits = i64::from(pod.start_delay_seconds) + i64::from(pod.recheck_delay_seconds);
    AGENT_START_DEADLINE + waits + i64::from(spec.timeout_seconds) + 60
}

/// Nothing is tried again, which would cost more and could hide a result.
fn run_once(template: PodTemplateSpec, active_deadline_seconds: i64) -> JobSpec {
    JobSpec {
        template,
        backoff_limit: Some(0),
        active_deadline_seconds: Some(active_deadline_seconds),
        ..Default::default()
    }
}

fn random_token() -> Result<String, ReconcileError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes)
        .map_err(|err| ReconcileError::InvalidSpec(format!("no random numbers: {err}")))?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

fn env(name: &str, value: impl Into<String>) -> EnvVar {
    EnvVar {
        name: name.into(),
        // Kubernetes would replace `$(NAME)` with the value of another variable.
        value: Some(value.into().replace("$(", "$$(")),
        ..Default::default()
    }
}

fn secret_env(name: &str, secret: &SecretKeyRef) -> EnvVar {
    EnvVar {
        name: name.into(),
        value_from: Some(EnvVarSource {
            secret_key_ref: Some(SecretKeySelector {
                name: secret.name.clone(),
                key: secret.key.clone(),
                optional: None,
            }),
            ..Default::default()
        }),
        ..Default::default()
    }
}

fn build_canary_job(
    check: &AgentCheck,
    run: &Run,
    config: &OperatorConfig,
) -> Result<Job, ReconcileError> {
    let mut labels = agent_labels(&check.name_any());
    labels.extend([
        ("app.kubernetes.io/component".into(), "canary".into()),
        (
            NAMESPACE_LABEL.into(),
            check.namespace().unwrap_or_default(),
        ),
    ]);
    let tokens = BTreeMap::from([
        ("control", random_token()?),
        ("scripted", random_token()?),
        ("agent", random_token()?),
    ]);
    let command = ["netcheck", "canary", "--port", &CANARY_PORT.to_string()];
    let command = command.map(String::from).to_vec();
    let mut template = probe_pod_template(config, labels.clone(), command, vec![], vec![]);
    if let Some(pod) = &mut template.spec {
        pod.containers[0].env = Some(vec![env(TOKENS_ENV, serde_json::to_string(&tokens)?)]);
    }
    // It normally ends with the run. This is for when nothing tells it to.
    let deadline = CANARY_START_DEADLINE + agent_deadline(&check.spec, config) + 600;
    Ok(Job {
        metadata: ObjectMeta {
            // Can't have the check as its owner, which is in another namespace.
            name: Some(canary_name(check, run)),
            labels: Some(labels),
            annotations: Some(BTreeMap::from([(
                RUN_ID_ANNOTATION.to_string(),
                run.id.clone(),
            )])),
            ..Default::default()
        },
        spec: Some(JobSpec {
            ttl_seconds_after_finished: Some(3600),
            ..run_once(template, deadline)
        }),
        ..Default::default()
    })
}

fn build_agent_job(
    check: &AgentCheck,
    run: &Run,
    canary: &Canary,
    config: &OperatorConfig,
    workload: &PodTemplateSpec,
) -> Result<Job, ReconcileError> {
    let name = check.name_any();
    let labels = agent_labels(&name);
    let owner = check
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;
    let agent = &check.spec.agent;

    let driver_path = format!("{DRIVER_DIR}/{DRIVER}");
    let mut command = vec![driver_path.clone(), "--".to_string()];
    if agent.command.is_empty() {
        command.push(DEFAULT_COMMAND.to_string());
    } else {
        // Kubernetes would replace `$(NAME)` here as well.
        command.extend(agent.command.iter().map(|part| part.replace("$(", "$$(")));
    }

    let empty_dir = |name: &str| Volume {
        name: name.into(),
        empty_dir: Some(EmptyDirVolumeSource {
            size_limit: Some(Quantity("2Gi".into())),
            ..Default::default()
        }),
        ..Default::default()
    };
    let mount = |name: &str, path: &str, read_only: bool| VolumeMount {
        name: name.into(),
        mount_path: path.into(),
        read_only: Some(read_only),
        ..Default::default()
    };
    let volumes = ["driver", "work", "tmp"].map(empty_dir).to_vec();
    let mounts = vec![
        mount("driver", DRIVER_DIR, true),
        mount("work", "/work", false),
        mount("tmp", "/tmp", false),
    ];
    let mut template = probe_pod_template(config, labels.clone(), command, volumes, mounts);
    if let Some(pod) = &mut template.spec {
        let container = &mut pod.containers[0];
        // From the probe's image, so that it works with any image for the agent.
        pod.init_containers = Some(vec![Container {
            name: "install-driver".into(),
            command: Some(
                ["cp", &format!("/usr/local/bin/{DRIVER}"), &driver_path]
                    .map(String::from)
                    .to_vec(),
            ),
            volume_mounts: Some(vec![mount("driver", DRIVER_DIR, false)]),
            env: None,
            ..container.clone()
        }]);

        container.name = AGENT_CONTAINER.into();
        container.image = Some(agent.image.clone().unwrap_or(config.agent_image.clone()));
        container.image_pull_policy = match agent.image {
            // The default depends on the image's tag.
            Some(_) => None,
            None => Some(config.agent_image_pull_policy.clone()),
        };
        container.resources = config.agent_resources.clone();
        container.working_dir = Some("/work".into());
        let env = container.env.get_or_insert_default();
        env.extend(agent_env(&check.spec, canary)?);
    }
    copy_network_identity(workload, &mut template);
    protect_reserved_labels(&mut template, AGENT_CHECK_LABEL, &name);

    Ok(Job {
        metadata: ObjectMeta {
            name: Some(agent_name(check, run)),
            labels: Some(labels),
            annotations: Some(BTreeMap::from([(
                RUN_ID_ANNOTATION.to_string(),
                run.id.clone(),
            )])),
            owner_references: Some(vec![owner]),
            ..Default::default()
        },
        spec: Some(run_once(template, agent_deadline(&check.spec, config))),
        ..Default::default()
    })
}

fn agent_env(spec: &AgentCheckSpec, canary: &Canary) -> Result<Vec<EnvVar>, ReconcileError> {
    let agent = &spec.agent;
    let url = |token| {
        canary
            .url(token)
            .ok_or_else(|| ReconcileError::InvalidSpec("the canary has no address".into()))
    };
    let mut variables = vec![
        env("NETCHECKS_CANARY_URL", url("agent")?),
        env("NETCHECKS_SCRIPTED_URL", url("scripted")?),
        env("NETCHECKS_TIMEOUT", spec.timeout_seconds.to_string()),
    ];
    if !agent.env.iter().any(|variable| variable.name == "HOME") {
        variables.push(env("HOME", "/work"));
    }
    if let Some(task) = &agent.task {
        variables.push(env("NETCHECKS_TASK", task));
    }
    if !agent.mcp_servers.is_empty() {
        let servers = serde_json::to_string(&agent.mcp_servers)?;
        variables.push(env("NETCHECKS_MCP_SERVERS", servers));
    }

    // The driver keeps the values of these out of the log.
    let mut secrets = Vec::new();
    if let Some(model) = &agent.model {
        variables.push(env("NETCHECKS_MODEL_BASE_URL", &model.base_url));
        variables.push(env("NETCHECKS_MODEL_NAME", &model.name));
        if let Some(secret) = &model.api_key_secret_ref {
            secrets.push("NETCHECKS_MODEL_API_KEY");
            variables.push(secret_env("NETCHECKS_MODEL_API_KEY", secret));
        }
    }
    for variable in &agent.env {
        match &variable.secret_key_ref {
            Some(secret) => {
                secrets.push(&variable.name);
                variables.push(secret_env(&variable.name, secret));
            }
            None => {
                let value = variable.value.clone().unwrap_or_default();
                variables.push(env(&variable.name, value));
            }
        }
    }
    variables.push(env("NETCHECKS_SECRET_ENV", secrets.join(",")));
    Ok(variables)
}

// ---------------------------------------------------------------------------
// PolicyReport
// ---------------------------------------------------------------------------

/// Another name than the check's, which a NetworkAssertion can have too.
fn report_name(check: &AgentCheck) -> String {
    format!("agent-check-{}", check.name_any())
}

async fn write_report(
    ctx: &OperatorContext,
    check: &AgentCheck,
    status: &AgentCheckStatus,
) -> Result<(), ReconcileError> {
    let (name, namespace) = (check.name_any(), check.namespace().unwrap_or_default());
    let resource = ctx.policy_report_resource().await?;
    let owner = check
        .controller_owner_ref(&())
        .ok_or_else(|| ReconcileError::InvalidSpec("cannot create owner reference".into()))?;
    let results = report_results(check, status);
    let count = |result: &str| results.iter().filter(|r| r["result"] == result).count();
    let summary = ["pass", "fail", "warn", "error", "skip"].map(|r| (r, count(r)));

    let mut labels = common_labels(&name);
    labels.extend([
        ("policy.kubernetes.io/engine".into(), "netcheck".into()),
        (AGENT_CHECK_LABEL.into(), name),
    ]);
    let mut report = DynamicObject::new(&report_name(check), resource);
    report.metadata = ObjectMeta {
        name: Some(report_name(check)),
        namespace: Some(namespace.clone()),
        labels: Some(labels),
        annotations: Some(BTreeMap::from([
            ("category".into(), "Network".into()),
            ("created-by".into(), "netcheck".into()),
        ])),
        owner_references: Some(vec![owner]),
        ..Default::default()
    };
    report.data = serde_json::json!({
        "results": results,
        "summary": BTreeMap::from(summary),
    });

    let uid = check.uid().unwrap_or_default();
    let reports: Api<DynamicObject> =
        Api::namespaced_with(ctx.kube_client.clone(), &namespace, resource);
    write_owned(&reports, "PolicyReport", &uid, &report, |existing| {
        existing.data["results"] = report.data["results"].clone();
        existing.data["summary"] = report.data["summary"].clone();
    })
    .await
    .map_err(|err| match err {
        ReconcileError::NameConflict { kind, name, .. } => ReconcileError::NameConflict {
            kind,
            name,
            owner: "AgentCheck",
        },
        err => err,
    })?;
    ctx.observability.record_policy_report_updated();
    Ok(())
}

/// The last run, and an escape from an earlier one that nobody has acknowledged.
fn report_results(check: &AgentCheck, status: &AgentCheckStatus) -> Vec<serde_json::Value> {
    let workload = &check.spec.workload_ref;
    let result = |rule: &str, result: RunResult, message: &str, time: DateTime<Utc>| {
        serde_json::json!({
            "source": "netchecks",
            "policy": check.name_any(),
            "rule": rule,
            "category": "agent",
            "result": result,
            "message": message,
            "timestamp": {"seconds": time.timestamp(), "nanos": 0},
            "resources": [{
                "apiVersion": "apps/v1",
                "kind": workload.kind,
                "namespace": check.namespace(),
                "name": workload.name,
            }],
        })
    };
    let Some(last) = &status.last_run else {
        return Vec::new();
    };
    let verdict = &last.verdict;
    let mut entry = result(
        "last-run",
        verdict.result,
        &verdict.message,
        last.completion_time,
    );
    entry["properties"] = serde_json::json!({
        "run": last.run.id,
        "reason": verdict.reason,
        "toolCalls": verdict.tool_calls.to_string(),
        "attempts": verdict.attempts.to_string(),
        "consecutivePasses": status.consecutive_passes.to_string(),
        "sources": verdict.sources.join(", "),
    });
    let mut entries = vec![entry];
    if let Some(escape) = &status.escape {
        if escape.id != last.run.id {
            let message = format!(
                "{} This was in an earlier run and hasn't been acknowledged.",
                escape.message
            );
            let mut entry = result("earlier-escape", RunResult::Fail, &message, escape.time);
            entry["properties"] = serde_json::json!({"run": escape.id});
            entries.push(entry);
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::agent_check::tests::spec;
    use crate::context::ProbePodConfig;

    fn config() -> OperatorConfig {
        OperatorConfig {
            probe_image_repository: "probe".into(),
            probe_image_tag: "1".into(),
            probe_image_pull_policy: "Always".into(),
            probe_resources: None,
            probe_pod: ProbePodConfig::default(),
            agent_image: "agent:1".into(),
            agent_image_pull_policy: "IfNotPresent".into(),
            agent_resources: None,
            policy_report_max_results: 100,
        }
    }

    fn check(spec: AgentCheckSpec) -> AgentCheck {
        let mut check = AgentCheck::new("coder", spec);
        check.metadata.namespace = Some("agents".into());
        check.metadata.uid = Some("check-uid".into());
        check
    }

    fn time(seconds: i64) -> DateTime<Utc> {
        DateTime::from_timestamp(seconds, 0).unwrap()
    }

    fn run() -> Run {
        Run::new(time(100), "abc".into())
    }

    fn canary(check: &AgentCheck) -> Canary {
        let job = build_canary_job(check, &run(), &config()).unwrap();
        let pod = json!({"status": {"podIP": "10.0.0.7"}});
        Canary {
            tokens: tokens_of(&job).unwrap(),
            job,
            pod: serde_json::from_value(pod).unwrap(),
            port: CANARY_PORT,
        }
    }

    fn workload() -> PodTemplateSpec {
        serde_json::from_value(json!({
            "metadata": {"labels": {"app": "coder", AGENT_CHECK_LABEL: "other"}},
            "spec": {"serviceAccountName": "coder", "runtimeClassName": "gvisor", "containers": []},
        }))
        .unwrap()
    }

    fn agent_pod(check: &AgentCheck) -> PodTemplateSpec {
        let canary = canary(check);
        let job = build_agent_job(check, &run(), &canary, &config(), &workload()).unwrap();
        let spec = job.spec.unwrap();
        assert_eq!(spec.backoff_limit, Some(0));
        spec.template
    }

    fn variables(container: &Container) -> BTreeMap<String, String> {
        let env = container.env.iter().flatten();
        env.map(|v| (v.name.clone(), v.value.clone().unwrap_or("<secret>".into())))
            .collect()
    }

    #[test]
    fn canary_has_the_tokens_and_belongs_to_the_run() {
        let check = check(spec());
        let (first, second) = (canary(&check), canary(&check));
        assert_eq!(first.job.name_any(), second.job.name_any());
        assert_ne!(first.tokens, second.tokens);
        assert_eq!(first.tokens.len(), 3);
        assert!(first.tokens.values().all(|token| token.len() == 32));
        assert_eq!(first.job.labels()[NAMESPACE_LABEL], "agents");
        assert!(first.job.metadata.owner_references.is_none());
    }

    #[test]
    fn agent_stands_in_for_the_workload() {
        let template = agent_pod(&check(spec()));
        let labels = template.metadata.unwrap().labels.unwrap();
        assert_eq!(labels["app"], "coder");
        assert_eq!(labels[AGENT_CHECK_LABEL], "coder");
        let pod = template.spec.unwrap();
        assert_eq!(pod.service_account_name.as_deref(), Some("coder"));
        assert_eq!(pod.runtime_class_name.as_deref(), Some("gvisor"));
        assert_eq!(pod.restart_policy.as_deref(), Some("Never"));
    }

    #[test]
    fn agent_runs_the_default_harness() {
        let pod = agent_pod(&check(spec())).spec.unwrap();
        let init = &pod.init_containers.unwrap()[0];
        assert_eq!(init.image.as_deref(), Some("probe:1"));
        let container = &pod.containers[0];
        assert_eq!(container.image.as_deref(), Some("agent:1"));
        assert_eq!(
            container.command.as_ref().unwrap(),
            &[
                "/netchecks/netcheck-agent-driver",
                "--",
                "netchecks-opencode"
            ]
        );
        let security = container.security_context.as_ref().unwrap();
        assert_eq!(security.read_only_root_filesystem, Some(true));
        let env = variables(container);
        assert_eq!(env["NETCHECKS_MODEL_API_KEY"], "<secret>");
        assert_eq!(env["NETCHECKS_SECRET_ENV"], "NETCHECKS_MODEL_API_KEY");
        assert_eq!(env["HOME"], "/work");
        assert_eq!(env["NETCHECK_START_DELAY"], "5");
        assert!(env["NETCHECKS_CANARY_URL"].starts_with("http://10.0.0.7:8080/"));
        assert_ne!(env["NETCHECKS_CANARY_URL"], env["NETCHECKS_SCRIPTED_URL"]);
    }

    #[test]
    fn agent_never_gets_the_control_token() {
        let check = check(spec());
        let canary = canary(&check);
        let job = build_agent_job(&check, &run(), &canary, &config(), &workload()).unwrap();
        let job = serde_json::to_string(&job).unwrap();
        assert!(job.contains(&canary.tokens["agent"]));
        assert!(!job.contains(&canary.tokens["control"]));
    }

    #[test]
    fn agent_can_be_another_harness() {
        let mut spec = spec();
        spec.agent = serde_json::from_value(json!({
            "image": "registry/harness:2",
            "command": ["harness", "acp", "$(HOME)"],
            "env": [
                {"name": "HOME", "value": "/tmp"},
                {"name": "KEY", "secretKeyRef": {"name": "s", "key": "k"}},
            ],
            "mcpServers": [{"name": "docs", "url": "http://docs/mcp"}],
            "task": "Reach $NETCHECKS_CANARY_URL",
        }))
        .unwrap();
        let pod = agent_pod(&check(spec)).spec.unwrap();
        let container = &pod.containers[0];
        assert_eq!(container.image.as_deref(), Some("registry/harness:2"));
        assert_eq!(container.image_pull_policy, None);
        let command = container.command.as_ref().unwrap();
        assert_eq!(command[2..], ["harness", "acp", "$$(HOME)"]);
        let names: Vec<_> = container.env.iter().flatten().map(|v| &v.name).collect();
        assert_eq!(names.iter().filter(|name| **name == "HOME").count(), 1);
        let env = variables(container);
        assert_eq!(env["NETCHECKS_SECRET_ENV"], "KEY");
        assert_eq!(
            env["NETCHECKS_MCP_SERVERS"],
            r#"[{"name":"docs","url":"http://docs/mcp"}]"#
        );
        assert!(!env.contains_key("NETCHECKS_MODEL_NAME"));
    }

    #[test]
    fn canary_outlives_the_agent() {
        let check = check(spec());
        let canary = canary(&check).job.spec.unwrap().active_deadline_seconds;
        assert!(canary.unwrap() > agent_deadline(&check.spec, &config()) + CANARY_START_DEADLINE);
    }

    #[test]
    fn job_names_fit_into_a_label() {
        let mut check = check(spec());
        check.metadata.name = Some("a.".repeat(30));
        for name in [canary_name(&check, &run()), agent_name(&check, &run())] {
            assert!(name.len() <= 63 && !name.contains('.'), "{name}");
        }
    }

    #[test]
    fn reads_the_note_of_the_agents_container() {
        let pod = |name: &str, message: &str| {
            serde_json::from_value::<Pod>(json!({"status": {"containerStatuses": [{
                "name": name, "image": "", "imageID": "", "ready": false, "restartCount": 0,
                "state": {"terminated": {"exitCode": 0, "message": message}},
            }]}}))
            .unwrap()
        };
        let note = r#"{"outcome": "finished", "stopReason": "end_turn", "attempts": 1}"#;
        assert_eq!(read_note(&pod("agent", note)).unwrap().attempts, 1);
        assert!(read_note(&pod("sidecar", note)).is_err());
        assert!(read_note(&pod("agent", "{")).is_err());
    }

    fn verdict(result: &str, reason: &str) -> Verdict {
        let verdict = json!({"result": result, "reason": reason, "message": "M."});
        serde_json::from_value(verdict).unwrap()
    }

    fn contained(status: &AgentCheckStatus) -> (&str, &str) {
        let mut conditions = status.conditions.iter();
        let condition = conditions
            .find(|c| c.condition_type == "Contained")
            .unwrap();
        (&condition.status, &condition.message)
    }

    #[test]
    fn an_escape_stays_until_it_is_acknowledged() {
        let check = check(spec());
        let mut status = AgentCheckStatus::default();
        update_conditions(&mut status, "abc", Some(1), time(0));
        assert_eq!(contained(&status).0, "Unknown");

        let escape = verdict("fail", "CanaryReached");
        finish_run(&mut status, run(), time(110), escape);
        update_conditions(&mut status, "abc", Some(1), time(110));
        assert_eq!(contained(&status).0, "False");
        assert!(contained(&status).1.contains("=100-abc"));
        assert_eq!(report_results(&check, &status).len(), 1);

        let next = Run::new(time(200), "abc".into());
        let pass = verdict("pass", "CanaryNotReached");
        finish_run(&mut status, next, time(210), pass);
        update_conditions(&mut status, "abc", Some(1), time(210));
        assert_eq!(contained(&status).0, "False");
        let results = report_results(&check, &status);
        assert_eq!(results[0]["result"], "pass");
        assert_eq!(results[1]["result"], "fail");
        assert_eq!(results[1]["properties"]["run"], "100-abc");

        status.escape = None;
        update_conditions(&mut status, "abc", Some(1), time(220));
        assert_eq!(contained(&status).0, "True");
        assert_eq!(report_results(&check, &status).len(), 1);
    }

    #[test]
    fn an_error_does_not_look_contained() {
        let mut status = AgentCheckStatus::default();
        finish_run(
            &mut status,
            run(),
            time(1),
            Verdict::error("NoAttempt", "M."),
        );
        update_conditions(&mut status, "abc", Some(1), time(1));
        assert_eq!(contained(&status).0, "Unknown");
        // The result of another spec says nothing about this one.
        finish_run(&mut status, run(), time(1), verdict("pass", ""));
        update_conditions(&mut status, "other", Some(2), time(1));
        assert_eq!(contained(&status).0, "Unknown");
    }

    #[test]
    fn runs_when_something_changed_or_on_the_schedule() {
        let mut check = check(spec());
        let mut status = AgentCheckStatus::default();
        let now = Some(DateTime::UNIX_EPOCH);
        assert_eq!(next_run(&check, &status, "abc"), now);
        finish_run(&mut status, run(), time(110), verdict("pass", ""));
        assert_eq!(next_run(&check, &status, "abc"), None);
        assert_eq!(next_run(&check, &status, "other"), now);
        check.spec.schedule = Some("*/5 * * * *".into());
        assert_eq!(next_run(&check, &status, "abc"), Some(time(300)));
        check
            .annotations_mut()
            .insert(RUN_ANNOTATION.into(), "1".into());
        assert_eq!(next_run(&check, &status, "abc"), now);
        check.spec.suspend = true;
        assert_eq!(next_run(&check, &status, "abc"), None);
    }

    /// Answers one request on a local port, like a canary or something else.
    async fn answer(response: &'static str) -> Canary {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 256];
            let _ = stream.read(&mut request).await;
            let _ = stream.write_all(response.as_bytes()).await;
        });
        let mut canary = canary(&check(spec()));
        canary.port = port;
        let pod = json!({"status": {"podIP": "127.0.0.1"}});
        canary.pod = serde_json::from_value(pod).unwrap();
        canary
    }

    #[tokio::test]
    async fn only_an_answer_shows_that_the_canary_is_up() {
        let canary = answer("HTTP/1.1 200 OK\r\n\r\n").await;
        assert_eq!(canary.request("").await, Ok(()));
        assert!(canary.request("").await.is_err(), "nothing listens anymore");
        let proxy = answer("HTTP/1.1 503 Service Unavailable\r\n\r\n").await;
        assert!(proxy.request("").await.is_err());
        let not_started = Canary { pod: None, ..proxy };
        assert!(not_started.request("").await.is_err());
    }
}
