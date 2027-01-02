//! netchecks-operator — Kubernetes controller for netchecks CRDs.
//!
//! Watches `NetworkAssertion` custom resources and reconciles them into
//! probe Jobs (or CronJobs), then collects results into PolicyReports. Does the
//! same for `NetworkMatrix` resources and ClusterPolicyReports, and runs the agents of
//! `AgentCheck` resources.

use std::fmt::Debug;
use std::sync::Arc;
use std::time::Duration;

use futures::StreamExt;
use k8s_openapi::api::batch::v1::{CronJob, Job};
use kube::api::ListParams;
use kube::core::error_boundary::DeserializeGuard;
use kube::runtime::reflector::ObjectRef;
use kube::runtime::{controller, watcher, Controller};
use kube::{Api, Client, ResourceExt};
use serde::de::DeserializeOwned;
use tracing::info;

use netchecks_operator::agent_check::AgentCheck;
use netchecks_operator::agent_check_reconciler::{self, AGENT_CHECK_LABEL, NAMESPACE_LABEL};
use netchecks_operator::checks::scheduled_checks;
use netchecks_operator::context::{OperatorConfig, OperatorContext};
use netchecks_operator::crd::NetworkAssertion;
use netchecks_operator::matrix::NetworkMatrix;
use netchecks_operator::matrix_reconciler::{self, MATRIX_LABEL};
use netchecks_operator::observability::{serve_health, OperatorObservability};
use netchecks_operator::reconciler::{error_policy, reconcile};
use netchecks_operator::watch_backoff::WatchBackoff;

/// The assertion a probe Job is for, going by its labels.
///
/// Only decides what to reconcile. Whether the Job really belongs to the assertion
/// is checked before its results are used.
fn assertion_of_job(job: Job) -> Option<ObjectRef<DeserializeGuard<NetworkAssertion>>> {
    let labels = job.labels();
    if labels.contains_key(MATRIX_LABEL) || labels.contains_key(AGENT_CHECK_LABEL) {
        return None;
    }
    let name = job.labels().get("app.kubernetes.io/instance")?;
    Some(ObjectRef::new(name).within(&job.namespace()?))
}

fn matrix_of_job(job: Job) -> Option<ObjectRef<NetworkMatrix>> {
    Some(ObjectRef::new(job.labels().get(MATRIX_LABEL)?))
}

/// The AgentCheck a Job is for. Its canary is in the operator's namespace.
fn agent_check_of_job(job: Job) -> Option<ObjectRef<AgentCheck>> {
    let name = job.labels().get(AGENT_CHECK_LABEL)?;
    let namespace = job.labels().get(NAMESPACE_LABEL).cloned();
    Some(ObjectRef::new(name).within(&namespace.or_else(|| job.namespace())?))
}

/// Wait until the API of a resource is there.
///
/// Its CRD can be missing if the CRDs aren't managed by the Helm chart. That must not
/// affect NetworkAssertions, or fill the log with failed watches.
async fn wait_for_api<K>(api: &Api<K>, kind: &str)
where
    K: Clone + DeserializeOwned + Debug,
{
    let mut is_reported = false;
    while let Err(error) = api.list(&ListParams::default().limit(1)).await {
        if !is_reported {
            tracing::warn!(%error, "{kind} API not available, will keep looking for it");
            is_reported = true;
        }
        tokio::time::sleep(Duration::from_secs(60)).await;
    }
}

/// Run the controller for NetworkMatrix resources, once their API is there.
async fn run_matrix_controller(ctx: Arc<OperatorContext>) {
    let client = ctx.kube_client.clone();
    let matrices: Api<NetworkMatrix> = Api::all(client.clone());
    wait_for_api(&matrices, "NetworkMatrix").await;

    Controller::new(matrices, watcher::Config::default())
        .watches(
            Api::<Job>::all(client),
            watcher::Config::default().labels(MATRIX_LABEL),
            matrix_of_job,
        )
        .trigger_backoff(WatchBackoff::default())
        .shutdown_on_signal()
        .run(
            matrix_reconciler::reconcile,
            matrix_reconciler::error_policy,
            ctx,
        )
        .for_each(|result| async move {
            if let Err(error) = result {
                tracing::error!(%error, "NetworkMatrix reconcile failed");
            }
        })
        .await;
}

/// Run the controller for AgentCheck resources, once their API is there.
async fn run_agent_check_controller(ctx: Arc<OperatorContext>) {
    let client = ctx.kube_client.clone();
    let checks: Api<AgentCheck> = Api::all(client.clone());
    wait_for_api(&checks, "AgentCheck").await;

    Controller::new(checks, watcher::Config::default())
        .watches(
            Api::<Job>::all(client),
            watcher::Config::default().labels(AGENT_CHECK_LABEL),
            agent_check_of_job,
        )
        .trigger_backoff(WatchBackoff::default())
        .shutdown_on_signal()
        .run(
            agent_check_reconciler::reconcile,
            agent_check_reconciler::error_policy,
            ctx,
        )
        .for_each(|result| async move {
            match result {
                // The Jobs of a deleted check are on their way out too.
                Ok(_) | Err(controller::Error::ObjectNotFound(_)) => {}
                Err(error) => tracing::error!(%error, "AgentCheck reconcile failed"),
            }
        })
        .await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Initialize structured JSON logging.
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .json()
        .with_target(false)
        .init();

    info!(
        version = env!("CARGO_PKG_VERSION"),
        "starting netchecks-operator"
    );

    // Load configuration from environment variables.
    let config = OperatorConfig::from_env();
    info!(
        probe_image = %format!("{}:{}", config.probe_image_repository, config.probe_image_tag),
        policy_report_max_results = config.policy_report_max_results,
        "operator configuration loaded"
    );

    // Build kube client from in-cluster config or KUBECONFIG.
    let client = Client::try_default().await?;

    // Set up observability (health endpoints + optional OTLP metrics).
    let observability = OperatorObservability::from_env()?;
    let http_addr = std::env::var("OPERATOR_HTTP_ADDR")
        .unwrap_or_else(|_| "0.0.0.0:8080".to_string())
        .parse()?;
    let observability_server = observability.clone();
    tokio::spawn(async move {
        if let Err(error) = serve_health(http_addr, observability_server).await {
            tracing::error!(%error, %http_addr, "health server exited");
        }
    });

    // Create the shared operator context.
    let ctx = Arc::new(OperatorContext::new(
        client.clone(),
        config,
        observability.clone(),
    ));

    // Resolve the PolicyReport API version up front so a missing or foreign
    // wgpolicyk8s.io CRD is visible in the startup logs. Not fatal: the
    // lookup is retried on the first reconcile that needs it.
    match ctx.policy_report_resource().await {
        Ok(resource) => info!(api_version = %resource.api_version, "PolicyReport API available"),
        Err(error) => tracing::warn!(
            %error,
            "PolicyReport API not available yet; NetworkAssertions cannot report results until it is"
        ),
    }

    // Watch all NetworkAssertion resources across all namespaces.
    let network_assertions: Api<DeserializeGuard<NetworkAssertion>> = Api::all(client.clone());
    let jobs: Api<Job> = Api::all(client.clone());
    let cronjobs: Api<CronJob> = Api::all(client);

    info!("starting controller");
    observability.mark_ready();

    let matrix_controller = tokio::spawn(run_matrix_controller(ctx.clone()));
    let agent_check_controller = tokio::spawn(run_agent_check_controller(ctx.clone()));

    let controller = Controller::new(network_assertions, watcher::Config::default());
    let assertions = controller.store();
    observability.observe_checks(move || {
        assertions
            .state()
            .iter()
            .filter_map(|na| na.0.as_ref().ok())
            .flat_map(scheduled_checks)
            .collect()
    });

    controller
        // Re-reconcile when probe Jobs change (e.g. when one completes). This isn't
        // `owns` because the Jobs of a scheduled assertion belong to its CronJob.
        .watches(
            jobs,
            watcher::Config::default().labels("app.kubernetes.io/name=netchecks"),
            assertion_of_job,
        )
        // Re-reconcile when owned CronJobs change (e.g. when a scheduled Job
        // is spawned or completes, the CronJob status is updated).
        .owns(cronjobs, watcher::Config::default())
        .trigger_backoff(WatchBackoff::default())
        .shutdown_on_signal()
        .run(reconcile, error_policy, ctx)
        .for_each(|result| async move {
            match result {
                Ok(action) => {
                    tracing::debug!(?action, "reconcile completed");
                }
                Err(error) => {
                    tracing::error!(%error, "reconcile failed");
                }
            }
        })
        .await;

    // Let a reconcile that has started finish, but don't wait for a missing CRD.
    let others = futures::future::join(matrix_controller, agent_check_controller);
    let _ = tokio::time::timeout(Duration::from_secs(10), others).await;

    observability.mark_not_ready();
    if let Err(error) = observability.shutdown() {
        tracing::warn!(%error, "failed to shut down observability");
    }
    info!("controller shut down");
    Ok(())
}
