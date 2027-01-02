//! netchecks-operator — Kubernetes controller for netchecks CRDs.
//!
//! Watches `NetworkAssertion` custom resources and reconciles them into
//! probe Jobs (or CronJobs), then collects results into PolicyReports. Does the
//! same for `NetworkMatrix` resources and ClusterPolicyReports. For `AgentCheck` resources,
//! it lets an AI agent look for a way around the network controls.

pub mod agent_check;
pub mod agent_check_reconciler;
pub mod checks;
pub mod context;
pub mod control;
pub mod crd;
pub mod finished_pods;
pub mod matrix;
pub mod matrix_reconciler;
pub mod observability;
pub mod ownership;
pub mod reconciler;
pub mod watch_backoff;
pub mod workload;
