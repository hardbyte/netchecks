//! Latest outcome and freshness of each rule in a NetworkAssertion.
//!
//! The state lives in `status.checks`, so it survives operator restarts and
//! disappears with the assertion. The metrics in [`crate::observability`] are
//! read from it.

use chrono::{DateTime, SubsecRound, Utc};
use serde_json::Value;

use crate::crd::{CheckResult, CheckStatus, NetworkAssertion, Rule};

/// Whether the probe that produced a set of results actually executed.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Execution {
    /// The probe ran, whether or not it managed to report results.
    Ran,
    /// The probe never started, so the results say nothing about when the
    /// check last ran.
    NeverStarted,
}

/// What one run reported for one rule.
#[derive(Debug, PartialEq)]
struct Observation {
    result: CheckResult,
    started_at: Option<DateTime<Utc>>,
    finished_at: Option<DateTime<Utc>>,
}

/// Read a timestamp from a result's `data`.
///
/// Truncated to the precision that `status.checks` stores, so that a run
/// compares equal to its own stored state.
pub fn result_timestamp(result: &Value, field: &str) -> Option<DateTime<Utc>> {
    let timestamp = result["data"][field].as_str()?;
    let parsed = DateTime::parse_from_rfc3339(timestamp).ok()?;
    Some(parsed.with_timezone(&Utc).trunc_subsecs(3))
}

/// Combine every result reported for a rule name.
///
/// Names are not required to be unique. The worst result wins, so that a
/// passing rule can't hide a failing one with the same name.
fn observe(name: &str, probe_results: &Value) -> Option<Observation> {
    probe_results["assertions"]
        .as_array()?
        .iter()
        .filter(|assertion| assertion["name"].as_str() == Some(name))
        .filter_map(|assertion| assertion["results"].as_array())
        .flatten()
        .map(|result| Observation {
            result: match result["status"].as_str() {
                Some("pass") => CheckResult::Pass,
                Some("fail") => CheckResult::Fail,
                Some("error") => CheckResult::Error,
                _ => CheckResult::Unknown,
            },
            started_at: result_timestamp(result, "startTimestamp"),
            finished_at: result_timestamp(result, "endTimestamp"),
        })
        .reduce(|a, b| Observation {
            result: a.result.max(b.result),
            started_at: a.started_at.into_iter().chain(b.started_at).min(),
            finished_at: a.finished_at.max(b.finished_at),
        })
}

/// Whether a run is newer than the one already recorded for this rule.
///
/// Every reconcile reads the latest finished run again, so most of the time
/// it isn't.
pub fn is_new_run(previous: &[CheckStatus], name: &str, finished_at: DateTime<Utc>) -> bool {
    previous
        .iter()
        .find(|check| check.name == name)
        .and_then(|check| check.last_run_time)
        .is_none_or(|last_run| finished_at > last_run)
}

/// Apply the results of a run to the recorded state of every rule.
///
/// Only rules in the spec are kept, which bounds the entries (and the metric
/// labels made from them) to configured names. All times come from the run
/// itself, so applying the same run again changes nothing.
pub fn update_checks(
    previous: &[CheckStatus],
    rules: &[Rule],
    probe_results: &Value,
    execution: Execution,
) -> Vec<CheckStatus> {
    let mut checks: Vec<CheckStatus> = Vec::with_capacity(rules.len());
    for rule in rules {
        if checks.iter().any(|check| check.name == rule.name) {
            continue;
        }
        let recorded = previous
            .iter()
            .find(|check| check.name == rule.name)
            .cloned()
            .unwrap_or_else(|| CheckStatus::never_completed(&rule.name));
        checks.push(match observe(&rule.name, probe_results) {
            Some(observation) => apply(recorded, observation, execution),
            None => recorded,
        });
    }
    checks
}

fn apply(recorded: CheckStatus, observed: Observation, execution: Execution) -> CheckStatus {
    if execution == Execution::NeverStarted {
        return CheckStatus {
            result: observed.result,
            ..recorded
        };
    }
    // The newest Job may have been deleted, leaving an older run as the latest.
    if observed.finished_at < recorded.last_run_time {
        return recorded;
    }
    CheckStatus {
        name: recorded.name,
        result: observed.result,
        last_run_time: observed.finished_at,
        last_success_time: match observed.result {
            CheckResult::Pass => observed.finished_at,
            _ => recorded.last_success_time,
        },
        last_duration_seconds: observed
            .started_at
            .zip(observed.finished_at)
            .map(|(start, end)| (end - start).num_milliseconds() as f64 / 1000.0),
    }
}

/// The state of one rule, with the names that identify it across the cluster.
#[derive(Debug, Clone, PartialEq)]
pub struct CheckSnapshot {
    pub namespace: String,
    pub assertion: String,
    pub status: CheckStatus,
}

/// The state of every rule of an assertion, for export as metrics.
///
/// One-time assertions are left out: they aren't expected to run again, so
/// their age says nothing.
pub fn scheduled_checks(na: &NetworkAssertion) -> Vec<CheckSnapshot> {
    if na.spec.schedule.is_none() {
        return Vec::new();
    }
    let recorded = na.status.as_ref().map_or(&[][..], |s| &s.checks);
    // Goes through the spec so that new rules show up as never completed and
    // removed rules are dropped before the next reconcile.
    update_checks(recorded, &na.spec.rules, &Value::Null, Execution::Ran)
        .into_iter()
        .map(|status| CheckSnapshot {
            namespace: na.metadata.namespace.clone().unwrap_or_default(),
            assertion: na.metadata.name.clone().unwrap_or_default(),
            status,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rules(names: &[&str]) -> Vec<Rule> {
        names
            .iter()
            .map(|name| serde_json::from_value(json!({"name": name, "type": "http"})).unwrap())
            .collect()
    }

    fn time(minute: u32) -> DateTime<Utc> {
        format!("2026-01-01T00:{minute:02}:02Z").parse().unwrap()
    }

    /// Output of a run at the given minute that took two seconds.
    fn run(minute: u32, results: &[(&str, &str)]) -> Value {
        let assertions: Vec<Value> = results
            .iter()
            .map(|(name, status)| {
                json!({"name": name, "results": [{"status": status, "data": {
                    "startTimestamp": format!("2026-01-01T00:{minute:02}:00.000000+00:00"),
                    "endTimestamp": format!("2026-01-01T00:{minute:02}:02.000400+00:00"),
                }}]})
            })
            .collect();
        json!({"assertions": assertions})
    }

    fn update(previous: &[CheckStatus], results: &Value) -> Vec<CheckStatus> {
        update_checks(previous, &rules(&["a"]), results, Execution::Ran)
    }

    #[test]
    fn pass_fail_pass_then_missed_schedule() {
        let passed = update(&[], &run(0, &[("a", "pass")]));
        assert_eq!(
            passed,
            [CheckStatus {
                name: "a".to_string(),
                result: CheckResult::Pass,
                last_run_time: Some(time(0)),
                last_success_time: Some(time(0)),
                last_duration_seconds: Some(2.0),
            }]
        );

        let failed = update(&passed, &run(1, &[("a", "fail")]));
        assert_eq!(failed[0].result, CheckResult::Fail);
        assert_eq!(failed[0].last_run_time, Some(time(1)));
        assert_eq!(failed[0].last_success_time, Some(time(0)));

        let recovered = update(&failed, &run(2, &[("a", "pass")]));
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(2)));

        // Nothing new ran: reconciling the same run leaves the times alone.
        assert_eq!(update(&recovered, &run(2, &[("a", "pass")])), recovered);
    }

    #[test]
    fn older_run_does_not_replace_a_newer_one() {
        let failed = update(&[], &run(5, &[("a", "fail")]));
        assert_eq!(update(&failed, &run(4, &[("a", "pass")])), failed);
    }

    #[test]
    fn probe_that_never_started_is_an_error_without_a_run() {
        let passed = update(&[], &run(0, &[("a", "pass")]));
        let checks = update_checks(
            &passed,
            &rules(&["a"]),
            &run(9, &[("a", "error")]),
            Execution::NeverStarted,
        );
        assert_eq!(
            checks,
            [CheckStatus {
                result: CheckResult::Error,
                ..passed[0].clone()
            }]
        );
        // The run counts normally if the probe starts after all.
        let recovered = update(&checks, &run(10, &[("a", "pass")]));
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(10)));
    }

    #[test]
    fn duplicate_rule_names_report_the_worst_result() {
        for results in [
            [("a", "pass"), ("a", "fail"), ("a", "error")],
            [("a", "fail"), ("a", "error"), ("a", "pass")],
        ] {
            let checks = update_checks(&[], &rules(&["a", "a"]), &run(0, &results), Execution::Ran);
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].result, CheckResult::Fail);
            assert_eq!(checks[0].last_success_time, None);
        }
    }

    #[test]
    fn only_configured_rules_are_tracked() {
        let checks = update_checks(
            &update(&[], &run(0, &[("a", "pass")])),
            &rules(&["b"]),
            &run(1, &[("a", "pass"), ("unexpected", "pass")]),
            Execution::Ran,
        );
        assert_eq!(checks, [CheckStatus::never_completed("b")]);
    }

    #[test]
    fn new_run_is_detected_at_stored_precision() {
        let results = run(3, &[("a", "pass")]);
        let finished_at =
            result_timestamp(&results["assertions"][0]["results"][0], "endTimestamp").unwrap();
        assert!(is_new_run(&[], "a", finished_at));

        let stored = serde_json::to_value(update(&[], &results)).unwrap();
        let stored: Vec<CheckStatus> = serde_json::from_value(stored).unwrap();
        assert!(!is_new_run(&stored, "a", finished_at));
        assert!(is_new_run(&stored, "a", time(4)));
    }

    #[test]
    fn only_scheduled_assertions_are_exported() {
        let mut na: NetworkAssertion = serde_json::from_value(json!({
            "apiVersion": "netchecks.io/v1",
            "kind": "NetworkAssertion",
            "metadata": {"name": "na", "namespace": "ns"},
            "spec": {"schedule": "@hourly", "rules": [{"name": "a"}, {"name": "new"}]},
            "status": {"checks": update(&[], &run(0, &[("a", "pass")]))},
        }))
        .unwrap();

        let snapshots = scheduled_checks(&na);
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].namespace, "ns");
        assert_eq!(snapshots[0].assertion, "na");
        assert_eq!(snapshots[0].status.last_run_time, Some(time(0)));
        assert_eq!(snapshots[1].status, CheckStatus::never_completed("new"));

        na.spec.schedule = None;
        assert!(scheduled_checks(&na).is_empty());
    }
}
