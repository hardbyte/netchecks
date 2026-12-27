//! Latest outcome and freshness of each rule in a NetworkAssertion.
//!
//! The state lives in `status.checks`, so it survives operator restarts and
//! disappears with the assertion. The metrics in [`crate::observability`] are
//! read from it.

use chrono::{DateTime, Utc};
use serde_json::Value;

use crate::crd::{CheckResult, CheckStatus, NetworkAssertion, Rule};

/// What one run says about one rule.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Observation {
    result: CheckResult,
    duration_seconds: Option<f64>,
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
            duration_seconds: duration_seconds(result),
        }
    }

    fn worst(self, other: Self) -> Self {
        Self {
            result: self.result.max(other.result),
            duration_seconds: match (self.duration_seconds, other.duration_seconds) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            },
        }
    }
}

/// How long a check took, from the times in its result.
pub fn duration_seconds(result: &Value) -> Option<f64> {
    let time = |field: &str| {
        let timestamp = result["data"][field].as_str()?;
        DateTime::parse_from_rfc3339(timestamp).ok()
    };
    let duration = time("endTimestamp")? - time("startTimestamp")?;
    Some(duration.num_milliseconds() as f64 / 1000.0)
}

/// Whether a run is newer than the one already recorded for this rule.
///
/// Every reconcile reads the latest finished run again, so most of the time
/// it isn't. `finished_at` is when the run's Job finished.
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
/// templates in them.
///
/// `finished_at` is when the run's Job finished. Unlike the times in the results,
/// which come from the clocks of different nodes, it puts runs in the right order.
/// Applying the same run again changes nothing, unless its results changed.
pub fn after_results(
    recorded: &[CheckStatus],
    rules: &[Rule],
    probe_results: &Value,
    finished_at: Option<DateTime<Utc>>,
) -> Vec<CheckStatus> {
    let results = probe_results["assertions"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|assertion| Some(Observation::of(&assertion["results"][0])));
    update(recorded, rules, results, finished_at)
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
        duration_seconds: None,
    };
    update(recorded, rules, rules.iter().map(|_| Some(error)), ran_at)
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
    update(recorded, rules, rules.iter().map(|_| None), None)
}

/// Apply what a run says about each rule to the recorded state.
///
/// Names are not required to be unique. Rules that share one also share an
/// entry, with the worst of their results, so that a pass can't hide a failure.
fn update(
    recorded: &[CheckStatus],
    rules: &[Rule],
    observations: impl IntoIterator<Item = Option<Observation>>,
    ran_at: Option<DateTime<Utc>>,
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
                Some(observation) => apply(check, observation, ran_at),
                None => check,
            }
        })
        .collect()
}

/// Apply what one run says to the recorded state of a rule.
///
/// `ran_at` is absent if it isn't known whether the check ran, such as when its
/// pod couldn't start.
fn apply(
    recorded: CheckStatus,
    observed: Observation,
    ran_at: Option<DateTime<Utc>>,
) -> CheckStatus {
    let Some(ran_at) = ran_at else {
        return CheckStatus {
            result: observed.result,
            ..recorded
        };
    };
    // The newest Job may have been deleted, leaving an older run as the latest.
    if recorded
        .last_run_time
        .is_some_and(|last_run| ran_at < last_run)
    {
        return recorded;
    }
    // A control can change the result of a run that is already recorded.
    let earlier_success = if recorded.last_success_time == Some(ran_at) {
        recorded.previous_success_time
    } else {
        recorded.last_success_time
    };
    let passed = observed.result == CheckResult::Pass;
    CheckStatus {
        name: recorded.name,
        result: observed.result,
        last_run_time: Some(ran_at),
        last_success_time: if passed {
            Some(ran_at)
        } else {
            earlier_success
        },
        previous_success_time: earlier_success.filter(|_| passed),
        last_duration_seconds: observed.duration_seconds,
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

    /// Results that took two seconds, by a clock that is a year ahead.
    fn results(results: &[&str]) -> Value {
        let assertions: Vec<Value> = results
            .iter()
            .map(|status| {
                json!({"name": "reported", "results": [{"status": status, "data": {
                    "startTimestamp": "2027-01-01T00:00:00.000000+00:00",
                    "endTimestamp": "2027-01-01T00:00:02.000400+00:00",
                }}]})
            })
            .collect();
        json!({"assertions": assertions})
    }

    /// Apply a run of one rule that finished at the given minute.
    fn run(recorded: &[CheckStatus], minute: u32, result: &str) -> Vec<CheckStatus> {
        after_results(
            recorded,
            &rules(&["a"]),
            &results(&[result]),
            Some(time(minute)),
        )
    }

    #[test]
    fn pass_fail_pass_then_missed_schedule() {
        let passed = run(&[], 0, "pass");
        assert_eq!(
            passed,
            [CheckStatus {
                name: "a".to_string(),
                result: CheckResult::Pass,
                last_run_time: Some(time(0)),
                last_success_time: Some(time(0)),
                previous_success_time: None,
                last_duration_seconds: Some(2.0),
            }]
        );

        let failed = run(&passed, 1, "fail");
        assert_eq!(failed[0].result, CheckResult::Fail);
        assert_eq!(failed[0].last_run_time, Some(time(1)));
        assert_eq!(failed[0].last_success_time, Some(time(0)));

        let recovered = run(&failed, 2, "pass");
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(2)));

        // Nothing new ran: reconciling the same run leaves the times alone.
        assert_eq!(run(&recovered, 2, "pass"), recovered);
    }

    #[test]
    fn withdrawn_pass_does_not_count_as_a_success() {
        let first = run(&[], 0, "pass");
        let second = run(&first, 5, "pass");
        assert_eq!(second[0].last_success_time, Some(time(5)));

        let withdrawn = run(&second, 5, "error");
        assert_eq!(withdrawn[0].result, CheckResult::Error);
        assert_eq!(withdrawn[0].last_run_time, Some(time(5)));
        assert_eq!(withdrawn[0].last_success_time, Some(time(0)));
        assert_eq!(run(&withdrawn, 5, "error"), withdrawn);
        assert_eq!(run(&withdrawn, 5, "pass"), second);

        let only_pass_withdrawn = run(&first, 0, "error");
        assert_eq!(only_pass_withdrawn[0].last_success_time, None);
    }

    #[test]
    fn older_run_does_not_replace_a_newer_one() {
        let failed = run(&[], 5, "fail");
        assert_eq!(run(&failed, 4, "pass"), failed);
    }

    #[test]
    fn crashed_probe_counts_as_a_run_without_a_duration() {
        let passed = run(&[], 0, "pass");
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
        let passed = run(&[], 0, "pass");
        let stuck = after_failure(&passed, &rules(&["a"]), None);
        assert_eq!(
            stuck,
            [CheckStatus {
                result: CheckResult::Error,
                ..passed[0].clone()
            }]
        );
        let recovered = run(&stuck, 10, "pass");
        assert_eq!(recovered[0].result, CheckResult::Pass);
        assert_eq!(recovered[0].last_success_time, Some(time(10)));
    }

    #[test]
    fn edited_spec_withdraws_results_but_not_times() {
        let passed = run(&[], 0, "pass");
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
        for statuses in [["pass", "fail", "error"], ["fail", "error", "pass"]] {
            let checks = after_results(
                &[],
                &rules(&["a", "a", "a"]),
                &self::results(&statuses),
                Some(time(0)),
            );
            assert_eq!(checks.len(), 1);
            assert_eq!(checks[0].result, CheckResult::Fail);
            assert_eq!(checks[0].last_success_time, None);
        }
    }

    #[test]
    fn results_are_matched_by_position_and_named_after_the_spec() {
        let recorded = run(&[], 0, "pass");
        // `results` reports other names than the spec, like a filled in template
        let checks = after_results(
            &recorded,
            &rules(&["{{ token }}", "b"]),
            &results(&["pass", "fail"]),
            Some(time(1)),
        );
        let summary: Vec<_> = checks.iter().map(|c| (c.name.as_str(), c.result)).collect();
        assert_eq!(
            summary,
            [("{{ token }}", CheckResult::Pass), ("b", CheckResult::Fail)]
        );
    }

    #[test]
    fn stored_run_is_not_new() {
        assert!(is_new_run(&[], "a", time(3)));
        let stored = serde_json::to_value(run(&[], 3, "pass")).unwrap();
        let stored: Vec<CheckStatus> = serde_json::from_value(stored).unwrap();
        assert!(!is_new_run(&stored, "a", time(3)));
        assert!(is_new_run(&stored, "a", time(4)));
    }

    #[test]
    fn only_scheduled_assertions_are_exported() {
        let mut na: NetworkAssertion = serde_json::from_value(json!({
            "apiVersion": "netchecks.io/v1",
            "kind": "NetworkAssertion",
            "metadata": {"name": "na", "namespace": "ns"},
            "spec": {"schedule": "@hourly", "rules": [{"name": "a"}, {"name": "new"}]},
            "status": {"checks": run(&[], 0, "pass")},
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
