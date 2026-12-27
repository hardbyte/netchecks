//! Latest outcome and freshness of each rule in a NetworkAssertion.
//!
//! The state lives in `status.checks`, so it survives operator restarts and
//! disappears with the assertion. The metrics in [`crate::observability`] are
//! read from it.

use chrono::{DateTime, SubsecRound, Utc};
use serde_json::Value;

use crate::crd::{CheckResult, CheckStatus, NetworkAssertion, Rule};

/// What one run says about one rule.
#[derive(Debug, Clone, PartialEq)]
struct Observation {
    result: CheckResult,
    started_at: Option<DateTime<Utc>>,
    /// Absent if it isn't known whether the check ran, such as when its pod
    /// couldn't start.
    finished_at: Option<DateTime<Utc>>,
}

impl Observation {
    fn of(result: &Value) -> Self {
        Self {
            result: match result["status"].as_str() {
                Some("pass") => CheckResult::Pass,
                Some("fail") => CheckResult::Fail,
                Some("error") => CheckResult::Error,
                _ => CheckResult::Unknown,
            },
            started_at: result_timestamp(result, "startTimestamp"),
            finished_at: result_timestamp(result, "endTimestamp"),
        }
    }

    fn worst(self, other: Self) -> Self {
        Self {
            result: self.result.max(other.result),
            started_at: self.started_at.into_iter().chain(other.started_at).min(),
            finished_at: self.finished_at.max(other.finished_at),
        }
    }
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

/// Whether a run is newer than the one already recorded for this rule.
///
/// Every reconcile reads the latest finished run again, so most of the time
/// it isn't.
pub fn is_new_run(recorded: &[CheckStatus], rule: &str, finished_at: DateTime<Utc>) -> bool {
    recorded
        .iter()
        .find(|check| check.name == rule)
        .and_then(|check| check.last_run_time)
        .is_none_or(|last_run| finished_at > last_run)
}

/// Apply the results of a run, which has one for each rule and in the same order.
///
/// The names in the results aren't used, because the probe fills in any
/// templates in them. All times come from the run, so applying it again changes
/// nothing.
pub fn after_results(
    recorded: &[CheckStatus],
    rules: &[Rule],
    probe_results: &Value,
) -> Vec<CheckStatus> {
    let results = probe_results["assertions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|assertion| Some(Observation::of(&assertion["results"][0])));
    update(recorded, rules, results)
}

/// Mark every rule as an error, because there are no results to use.
///
/// `ran_at` is when the probe failed, if it is known to have run.
pub fn after_failure(
    recorded: &[CheckStatus],
    rules: &[Rule],
    ran_at: Option<DateTime<Utc>>,
) -> Vec<CheckStatus> {
    let error = Observation {
        result: CheckResult::Error,
        started_at: None,
        finished_at: ran_at,
    };
    update(recorded, rules, rules.iter().map(|_| Some(error.clone())))
}

/// Withdraw every result, because the current spec hasn't completed a run.
///
/// The times are kept. They are still when the rule last ran and passed, and an
/// alert on them has to keep working if the new spec never runs.
pub fn without_results(recorded: &[CheckStatus], rules: &[Rule]) -> Vec<CheckStatus> {
    let mut checks = current(recorded, rules);
    for check in &mut checks {
        check.result = CheckResult::Unknown;
    }
    checks
}

/// The recorded state of the rules in the spec.
///
/// Rules that were removed are dropped, which bounds the entries, and the metric
/// labels made from them, to configured names. New rules have never completed.
fn current(recorded: &[CheckStatus], rules: &[Rule]) -> Vec<CheckStatus> {
    update(recorded, rules, rules.iter().map(|_| None))
}

/// Apply what a run says about each rule to the recorded state.
///
/// Names are not required to be unique. Rules that share one also share an
/// entry, with the worst of their results, so that a pass can't hide a failure.
fn update(
    recorded: &[CheckStatus],
    rules: &[Rule],
    observations: impl IntoIterator<Item = Option<Observation>>,
) -> Vec<CheckStatus> {
    let mut by_name: Vec<(&str, Option<Observation>)> = Vec::with_capacity(rules.len());
    let mut observations = observations.into_iter();
    for rule in rules {
        let observation = observations.next().flatten();
        match by_name.iter_mut().find(|(name, _)| *name == rule.name) {
            Some((_, other)) => {
                *other = match (other.take(), observation) {
                    (Some(a), Some(b)) => Some(a.worst(b)),
                    (a, b) => a.or(b),
                }
            }
            None => by_name.push((&rule.name, observation)),
        }
    }
    by_name
        .into_iter()
        .map(|(name, observation)| {
            let check = recorded
                .iter()
                .find(|check| check.name == name)
                .cloned()
                .unwrap_or_else(|| CheckStatus::never_completed(name));
            match observation {
                Some(observation) => apply(check, observation),
                None => check,
            }
        })
        .collect()
}

fn apply(recorded: CheckStatus, observed: Observation) -> CheckStatus {
    let Some(finished_at) = observed.finished_at else {
        return CheckStatus {
            result: observed.result,
            ..recorded
        };
    };
    // The newest Job may have been deleted, leaving an older run as the latest.
    if recorded
        .last_run_time
        .is_some_and(|last_run| finished_at < last_run)
    {
        return recorded;
    }
    CheckStatus {
        name: recorded.name,
        result: observed.result,
        last_run_time: Some(finished_at),
        last_success_time: match observed.result {
            CheckResult::Pass => Some(finished_at),
            _ => recorded.last_success_time,
        },
        last_duration_seconds: observed
            .started_at
            .map(|started_at| (finished_at - started_at).num_milliseconds() as f64 / 1000.0),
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
    current(recorded, &na.spec.rules)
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
    fn run(minute: u32, results: &[&str]) -> Value {
        let assertions: Vec<Value> = results
            .iter()
            .map(|status| {
                json!({"name": "reported", "results": [{"status": status, "data": {
                    "startTimestamp": format!("2026-01-01T00:{minute:02}:00.000000+00:00"),
                    "endTimestamp": format!("2026-01-01T00:{minute:02}:02.000400+00:00"),
                }}]})
            })
            .collect();
        json!({"assertions": assertions})
    }

    fn update(recorded: &[CheckStatus], results: &Value) -> Vec<CheckStatus> {
        after_results(recorded, &rules(&["a"]), results)
    }

    #[test]
    fn pass_fail_pass_then_missed_schedule() {
        let passed = update(&[], &run(0, &["pass"]));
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

        let failed = update(&passed, &run(1, &["fail"]));
        assert_eq!(failed[0].result, CheckResult::Fail);
        assert_eq!(failed[0].last_run_time, Some(time(1)));
        assert_eq!(failed[0].last_success_time, Some(time(0)));

        let recovered = update(&failed, &run(2, &["pass"]));
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(2)));

        // Nothing new ran: reconciling the same run leaves the times alone.
        assert_eq!(update(&recovered, &run(2, &["pass"])), recovered);
    }

    #[test]
    fn older_run_does_not_replace_a_newer_one() {
        let failed = update(&[], &run(5, &["fail"]));
        assert_eq!(update(&failed, &run(4, &["pass"])), failed);
    }

    #[test]
    fn crashed_probe_counts_as_a_run_without_a_duration() {
        let passed = update(&[], &run(0, &["pass"]));
        assert_eq!(
            after_failure(&passed, &rules(&["a"]), Some(time(3))),
            [CheckStatus {
                result: CheckResult::Error,
                last_run_time: Some(time(3)),
                last_duration_seconds: None,
                ..passed[0].clone()
            }]
        );
    }

    #[test]
    fn failure_without_a_run_keeps_the_times() {
        let passed = update(&[], &run(0, &["pass"]));
        let stuck = after_failure(&passed, &rules(&["a"]), None);
        assert_eq!(
            stuck,
            [CheckStatus {
                result: CheckResult::Error,
                ..passed[0].clone()
            }]
        );
        let recovered = update(&stuck, &run(10, &["pass"]));
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(10)));
    }

    #[test]
    fn edited_spec_withdraws_results_but_not_times() {
        let passed = update(&[], &run(0, &["pass"]));
        assert_eq!(
            without_results(&passed, &rules(&["a", "new"])),
            [
                CheckStatus {
                    result: CheckResult::Unknown,
                    ..passed[0].clone()
                },
                CheckStatus::never_completed("new"),
            ]
        );
    }

    #[test]
    fn duplicate_rule_names_report_the_worst_result() {
        for results in [["pass", "fail", "error"], ["fail", "error", "pass"]] {
            let checks = after_results(&[], &rules(&["a", "a", "a"]), &run(0, &results));
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].result, CheckResult::Fail);
            assert_eq!(checks[0].last_success_time, None);
        }
    }

    #[test]
    fn results_are_matched_by_position_and_named_after_the_spec() {
        let recorded = update(&[], &run(0, &["pass"]));
        // `run` reports other names than the spec, like a filled in template
        let checks = after_results(
            &recorded,
            &rules(&["{{ token }}", "b"]),
            &run(1, &["pass", "fail"]),
        );
        let summary: Vec<_> = checks.iter().map(|c| (c.name.as_str(), c.result)).collect();
        assert_eq!(
            summary,
            [("{{ token }}", CheckResult::Pass), ("b", CheckResult::Fail)]
        );
    }

    #[test]
    fn new_run_is_detected_at_stored_precision() {
        let results = run(3, &["pass"]);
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
            "status": {"checks": update(&[], &run(0, &["pass"]))},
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
