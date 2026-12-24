//! `control` on a rule: evidence that a blocked destination is actually up.
//!
//! An `expected: fail` rule also passes when the destination is down. A control
//! names a rule of another NetworkAssertion that reaches the same destination
//! from somewhere that is allowed to, and the blocked result only counts if that
//! rule passed at about the same time.

use std::net::IpAddr;

use kube::api::DynamicObject;
use kube::ResourceExt;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use crate::crd::{is_object_name, NetworkAssertion, Rule};
use crate::ownership::is_controlled_by;
use crate::reconciler::SPEC_GENERATION_ANNOTATION;

/// Annotation listing the namespaces whose assertions may use this one as a
/// control, separated by commas, or `*` for all of them.
///
/// Using a control shows its result to someone who may not be able to read that
/// namespace, so the owner has to agree.
pub const ALLOW_CONTROL_ANNOTATION: &str = "netchecks.io/allow-control-from";

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Control {
    /// Name of the NetworkAssertion.
    pub assertion: String,
    /// Name of the rule in that assertion.
    pub rule: String,
    /// Namespace of the assertion, if it's a different one.
    #[serde(default)]
    pub namespace: Option<String>,
    /// How far apart the two results can be.
    #[serde(default = "default_max_age_seconds")]
    pub max_age_seconds: u64,
}

fn default_max_age_seconds() -> u64 {
    3600
}

impl Control {
    /// The control of a rule, if it has one.
    pub fn of(rule: &Rule) -> Result<Option<Self>, String> {
        match rule.fields.get("control") {
            None | Some(Value::Null) => Ok(None),
            Some(value) => serde_json::from_value(value.clone())
                .map(Some)
                .map_err(|err| format!("invalid control: {err}")),
        }
    }
}

/// Check the controls of an assertion, as far as possible without looking them up.
pub fn validate_controls(na: &NetworkAssertion) -> Result<(), String> {
    for rule in &na.spec.rules {
        validate_control(na, rule).map_err(|err| format!("rule \"{}\": {err}", rule.name))?;
    }
    Ok(())
}

fn validate_control(na: &NetworkAssertion, rule: &Rule) -> Result<(), String> {
    let Some(control) = Control::of(rule)? else {
        return Ok(());
    };
    if text_field(rule, "expected") != Some("fail") {
        return Err("control can only be used with `expected: fail`".into());
    }
    if !has_destination(rule) {
        return Err("control can only be used on tcp and http rules".into());
    }
    if control.max_age_seconds == 0 {
        return Err("control.maxAgeSeconds must be at least 1".into());
    }
    if !is_object_name(&control.assertion) {
        return Err("control.assertion is not a valid name".into());
    }
    if control
        .namespace
        .as_deref()
        .is_some_and(|ns| !is_object_name(ns))
    {
        return Err("control.namespace is not a valid name".into());
    }
    let same_namespace = control.namespace.is_none() || control.namespace == na.namespace();
    if same_namespace && control.assertion == na.name_any() {
        return Err(
            "control must refer to another NetworkAssertion, because the rules of one assertion \
             all run in the same pod"
                .into(),
        );
    }
    Ok(())
}

fn text_field<'a>(rule: &'a Rule, field: &str) -> Option<&'a str> {
    rule.fields.get(field).and_then(Value::as_str)
}

fn has_destination(rule: &Rule) -> bool {
    matches!(text_field(rule, "type"), Some("tcp" | "http"))
}

/// Whether an assertion lets assertions in `namespace` use it as a control.
pub fn allows_control_from(na: &NetworkAssertion, namespace: &str) -> bool {
    na.annotations()
        .get(ALLOW_CONTROL_ANNOTATION)
        .is_some_and(|allowed| {
            allowed
                .split(',')
                .map(str::trim)
                .any(|entry| entry == "*" || entry == namespace)
        })
}

/// What was found when a control was looked up.
#[derive(Debug, PartialEq)]
pub struct Verdict {
    /// Why the control doesn't show that the destination is up.
    pub problem: Option<String>,
    /// Details for the PolicyReport.
    evidence: Map<String, Value>,
}

impl Verdict {
    fn new(control: &Control, own_namespace: &str) -> Self {
        let evidence = json!({
            "namespace": control.namespace.as_deref().unwrap_or(own_namespace),
            "assertion": control.assertion,
            "rule": control.rule,
        });
        Self {
            problem: None,
            evidence: evidence.as_object().cloned().unwrap_or_default(),
        }
    }

    /// The control could not be used, for example because it doesn't exist.
    pub fn unavailable(control: &Control, own_namespace: &str, problem: String) -> Self {
        Self {
            problem: Some(problem),
            ..Self::new(control, own_namespace)
        }
    }

    /// Record the verdict in a result of the probe's output, turning a `pass`
    /// that isn't backed by the control into an `error`.
    pub fn apply(self, result: &mut Value) {
        let mut evidence = self.evidence;
        evidence.insert("satisfied".into(), json!(self.problem.is_none()));
        result["control"] = Value::Object(evidence);
        if let Some(problem) = self.problem {
            result["status"] = json!("error");
            result["message"] = json!(format!(
                "Access was blocked, but the control doesn't show that the destination is up: {problem}"
            ));
        }
    }
}

/// Decide whether a control backs up a blocked result.
///
/// `result` is the blocked result in the probe's output. `target` is the
/// assertion the control refers to, and `report` its PolicyReport.
pub fn check_control(
    control: &Control,
    own_namespace: &str,
    result: &Value,
    target: &NetworkAssertion,
    report: Option<&DynamicObject>,
) -> Verdict {
    let mut verdict = Verdict::new(control, own_namespace);
    verdict.problem = find_problem(
        control,
        own_namespace,
        result,
        target,
        report,
        &mut verdict.evidence,
    )
    .err();
    verdict
}

fn find_problem(
    control: &Control,
    own_namespace: &str,
    result: &Value,
    target: &NetworkAssertion,
    report: Option<&DynamicObject>,
    evidence: &mut Map<String, Value>,
) -> Result<(), String> {
    let name = &control.assertion;
    let rule = only(
        target
            .spec
            .rules
            .iter()
            .filter(|rule| rule.name == control.rule),
    )
    .map_err(|count| format!("{name} has {count} rules named \"{}\"", control.rule))?;
    if text_field(rule, "expected") == Some("fail") {
        return Err("the control rule has `expected: fail`, so it doesn't reach anything".into());
    }
    if !has_destination(rule) {
        return Err("the control rule must be a tcp or http rule".into());
    }

    let generation = target.metadata.generation.unwrap_or(0).to_string();
    let report = report
        .filter(|report| is_controlled_by(&report.metadata, &target.uid().unwrap_or_default()))
        .filter(|report| report.annotations().get(SPEC_GENERATION_ANNOTATION) == Some(&generation))
        .ok_or_else(|| format!("{name} has no results for its current spec yet"))?;
    let entry = only(
        report.data["results"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|entry| entry["policy"] == control.rule.as_str()),
    )
    .map_err(|count| format!("the PolicyReport of {name} has {count} results for the rule"))?;

    evidence.insert("specGeneration".into(), json!(generation));
    evidence.insert("result".into(), entry["result"].clone());
    let checked_at = entry["timestamp"]["seconds"].as_i64();
    if let Some(time) = checked_at.and_then(|time| chrono::DateTime::from_timestamp(time, 0)) {
        evidence.insert(
            "timestamp".into(),
            json!(time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)),
        );
    }

    // The probe's output has the destination with any templates filled in. The
    // same template can stand for something else in another assertion.
    let own_destination = Destination::from_spec(&result["spec"])?;
    let destination = Destination::from_spec(&embedded_json(&entry["properties"]["spec"]))?;
    evidence.insert("destination".into(), json!(destination.to_string()));
    if own_destination != destination {
        return Err(format!(
            "the control checks {destination}, but this rule checks {own_destination}"
        ));
    }
    let same_namespace = control
        .namespace
        .as_deref()
        .is_none_or(|namespace| namespace == own_namespace);
    destination.check_shared(same_namespace)?;

    if entry["result"] != "pass" {
        return Err(format!(
            "the control's result is `{}`",
            entry["result"].as_str().unwrap_or("unknown")
        ));
    }
    // A custom validation pattern can pass without reaching the destination.
    if embedded_json(&entry["properties"]["data"])["outcome"] != "reached" {
        return Err("the control passed without recording that it reached the destination".into());
    }

    let own_time = finished_at(result).ok_or("this result has no timestamp")?;
    let control_time = checked_at.ok_or("the control's result has no timestamp")?;
    let apart = own_time.abs_diff(control_time);
    if apart > control.max_age_seconds {
        return Err(format!(
            "the control ran {apart} seconds {} this check, and maxAgeSeconds is {}",
            if control_time < own_time {
                "before"
            } else {
                "after"
            },
            control.max_age_seconds
        ));
    }
    Ok(())
}

/// The only item, or how many there are.
fn only<T>(mut items: impl Iterator<Item = T>) -> Result<T, usize> {
    match (items.next(), items.next()) {
        (Some(item), None) => Ok(item),
        (None, _) => Err(0),
        (Some(_), Some(_)) => Err(2 + items.count()),
    }
}

/// PolicyReport properties are strings, so structured ones hold JSON.
fn embedded_json(property: &Value) -> Value {
    property
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// When a result in the probe's output was recorded, in seconds since the epoch.
fn finished_at(result: &Value) -> Option<i64> {
    let time = result["data"]["endTimestamp"].as_str()?;
    chrono::DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|time| time.timestamp())
}

/// Evidence for this same result that an earlier reconcile already accepted.
///
/// The control may have run again since then, too long after a result that
/// isn't refreshed, but what it showed at the time still holds.
pub fn accepted_earlier(
    result: &Value,
    rule_name: &str,
    generation: &str,
    own_report: Option<&DynamicObject>,
) -> Option<Value> {
    let report = own_report?;
    if report.annotations().get(SPEC_GENERATION_ANNOTATION)? != generation {
        return None;
    }
    let finished_at = finished_at(result)?;
    let entry = only(
        report.data["results"]
            .as_array()?
            .iter()
            .filter(|entry| entry["policy"] == rule_name),
    )
    .ok()?;
    let evidence = embedded_json(&entry["properties"]["control"]);
    (entry["result"] == "pass"
        && entry["timestamp"]["seconds"] == finished_at
        && evidence["satisfied"] == true)
        .then_some(evidence)
}

/// Where a tcp or http check connects to.
#[derive(Debug, PartialEq)]
struct Destination {
    host: String,
    port: u16,
}

impl Destination {
    /// Read the destination from the `spec` that the probe reports with a result.
    fn from_spec(spec: &Value) -> Result<Self, String> {
        let destination = match spec["type"].as_str() {
            Some("tcp") => spec["host"].as_str().zip(match &spec["port"] {
                Value::String(port) => port.parse().ok(),
                port => port.as_u64().and_then(|port| port.try_into().ok()),
            }),
            Some("http") => {
                let url = spec["url"]
                    .as_str()
                    .and_then(|url| url::Url::parse(url).ok());
                return url
                    .as_ref()
                    .and_then(|url| url.host_str().zip(url.port_or_known_default()))
                    .map(|(host, port)| Self::new(host, port))
                    .ok_or_else(|| "a destination could not be read from the results".to_string());
            }
            _ => None,
        };
        destination
            .map(|(host, port)| Self::new(host, port))
            .ok_or_else(|| "a destination could not be read from the results".to_string())
    }

    fn new(host: &str, port: u16) -> Self {
        let host = host.trim().trim_start_matches('[').trim_end_matches(']');
        let host = match host.parse::<IpAddr>() {
            Ok(address) => address.to_string(),
            Err(_) => host.trim_end_matches('.').to_ascii_lowercase(),
        };
        Self { host, port }
    }

    /// Reject names and addresses that mean something else in another pod.
    fn check_shared(&self, same_namespace: bool) -> Result<(), String> {
        let is_local = match self.host.parse::<IpAddr>() {
            Ok(address) => address.is_loopback() || address.is_unspecified(),
            Err(_) => self.host == "localhost" || self.host.ends_with(".localhost"),
        };
        if is_local {
            return Err(format!("{self} is a different destination in every pod"));
        }
        let is_short_name = !self.host.contains(['.', ':']);
        if is_short_name && !same_namespace {
            return Err(format!(
                "\"{}\" is a different Service in each namespace; include the namespace in both \
                 rules, as in \"{}.<namespace>\"",
                self.host, self.host
            ));
        }
        Ok(())
    }
}

impl std::fmt::Display for Destination {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TIME: &str = "2026-01-01T01:00:00+00:00";
    const SECONDS: i64 = 1767229200;

    fn assertion(name: &str, rules: Value) -> NetworkAssertion {
        serde_json::from_value(json!({
            "apiVersion": "netchecks.io/v1",
            "kind": "NetworkAssertion",
            "metadata": {"name": name, "namespace": "ns", "uid": "target-uid", "generation": 3},
            "spec": {"rules": rules},
        }))
        .unwrap()
    }

    fn validate(rule: Value) -> Result<(), String> {
        validate_controls(&assertion("blocked", json!([rule])))
    }

    #[test]
    fn controls_are_validated() {
        let rule = |control: Value| json!({"name": "r", "type": "tcp", "host": "db", "port": 1, "expected": "fail", "control": control});
        let good = json!({"assertion": "up", "rule": "db"});
        assert_eq!(validate(rule(good.clone())), Ok(()));
        // The same name in another namespace is another assertion.
        assert_eq!(
            validate(rule(
                json!({"assertion": "blocked", "rule": "db", "namespace": "other"})
            )),
            Ok(())
        );

        for bad in [
            json!("up"),
            json!({"assertion": "up"}),
            json!({"assertion": "up", "rule": "db", "maxAge": 1}),
            json!({"assertion": "up", "rule": "db", "maxAgeSeconds": 0}),
            json!({"assertion": "up", "rule": "db", "maxAgeSeconds": -1}),
            json!({"assertion": "../up", "rule": "db"}),
            json!({"assertion": "up", "rule": "db", "namespace": "a/b"}),
            json!({"assertion": "blocked", "rule": "db"}),
            json!({"assertion": "blocked", "rule": "db", "namespace": "ns"}),
        ] {
            assert!(validate(rule(bad.clone())).is_err(), "{bad}");
        }

        let mut passing = rule(good.clone());
        passing["expected"] = json!("pass");
        assert!(validate(passing).unwrap_err().contains("expected: fail"));
        let mut dns = rule(good);
        dns["type"] = json!("dns");
        assert!(validate(dns).unwrap_err().contains("tcp and http"));
    }

    #[test]
    fn other_namespaces_need_permission() {
        let mut na = assertion("up", json!([]));
        assert!(!allows_control_from(&na, "a"));
        for (value, allowed) in [
            ("a", true),
            ("b, a", true),
            ("*", true),
            ("ab,b", false),
            ("", false),
        ] {
            na.annotations_mut()
                .insert(ALLOW_CONTROL_ANNOTATION.to_string(), value.to_string());
            assert_eq!(allows_control_from(&na, "a"), allowed, "{value}");
        }
    }

    /// A blocked result, its control and the control's report, all in order.
    struct Case {
        control: Value,
        result: Value,
        rule: Value,
        entry: Value,
        report_metadata: Value,
    }

    impl Case {
        fn new() -> Self {
            Self {
                control: json!({"assertion": "up", "rule": "db"}),
                result: json!({
                    "status": "pass",
                    "spec": {"type": "tcp", "host": "db.prod", "port": 443},
                    "data": {"outcome": "blocked", "endTimestamp": TIME},
                }),
                rule: json!({"name": "db", "type": "tcp", "host": "db.prod", "port": 443}),
                entry: Self::entry(
                    json!({"type": "tcp", "host": "db.prod", "port": 443}),
                    "reached",
                ),
                report_metadata: json!({
                    "annotations": {(SPEC_GENERATION_ANNOTATION): "3"},
                    "ownerReferences": [{
                        "apiVersion": "netchecks.io/v1", "kind": "NetworkAssertion",
                        "name": "up", "uid": "target-uid", "controller": true,
                    }],
                }),
            }
        }

        fn entry(spec: Value, outcome: &str) -> Value {
            json!({
                "policy": "db",
                "result": "pass",
                "timestamp": {"seconds": SECONDS - 60, "nanos": 0},
                "properties": {
                    "spec": spec.to_string(),
                    "data": json!({"outcome": outcome}).to_string(),
                },
            })
        }

        fn destinations(own: Value, control: Value) -> Self {
            let mut case = Self::new();
            case.result["spec"] = own;
            case.entry = Self::entry(control, "reached");
            case
        }

        fn check(&self) -> Verdict {
            let report = serde_json::from_value(json!({
                "metadata": self.report_metadata,
                "results": [self.entry, {"policy": "unrelated", "result": "fail"}],
            }))
            .unwrap();
            check_control(
                &serde_json::from_value(self.control.clone()).unwrap(),
                "ns",
                &self.result,
                &assertion("up", json!([self.rule])),
                Some(&report),
            )
        }

        #[track_caller]
        fn assert_problem(&self, expected: &str) {
            let problem = self.check().problem.expect("should not be satisfied");
            assert!(problem.contains(expected), "{problem}");
        }
    }

    #[test]
    fn satisfied_control_keeps_the_pass_and_records_evidence() {
        let case = Case::new();
        let mut result = case.result.clone();
        case.check().apply(&mut result);
        assert_eq!(result["status"], "pass");
        assert_eq!(result.get("message"), None);
        assert_eq!(
            result["control"],
            json!({
                "namespace": "ns", "assertion": "up", "rule": "db", "destination": "db.prod:443",
                "result": "pass", "specGeneration": "3", "timestamp": "2026-01-01T00:59:00Z",
                "satisfied": true,
            })
        );
    }

    #[test]
    fn unsatisfied_control_turns_the_pass_into_an_error() {
        let mut case = Case::new();
        case.entry["result"] = json!("fail");
        let mut result = case.result.clone();
        case.check().apply(&mut result);
        assert_eq!(result["status"], "error");
        assert!(result["message"]
            .as_str()
            .unwrap()
            .contains("result is `fail`"));
        assert_eq!(result["control"]["satisfied"], false);
        assert_eq!(result["control"]["result"], "fail");
    }

    #[test]
    fn control_rule_must_exist_and_expect_success() {
        let mut case = Case::new();
        case.rule["name"] = json!("other");
        case.assert_problem("0 rules named");

        let mut case = Case::new();
        case.rule["expected"] = json!("fail");
        case.assert_problem("expected: fail");

        let mut case = Case::new();
        case.rule["type"] = json!("dns");
        case.assert_problem("tcp or http");
    }

    #[test]
    fn control_report_must_be_current_and_genuine() {
        let mut case = Case::new();
        case.report_metadata["annotations"][SPEC_GENERATION_ANNOTATION] = json!("2");
        case.assert_problem("current spec");

        let mut case = Case::new();
        case.report_metadata["annotations"] = json!({});
        case.assert_problem("current spec");

        let mut case = Case::new();
        case.report_metadata["ownerReferences"][0]["uid"] = json!("other");
        case.assert_problem("current spec");

        let mut case = Case::new();
        case.entry["policy"] = json!("other");
        case.assert_problem("0 results");
    }

    #[test]
    fn control_must_have_reached_the_destination() {
        let mut case = Case::new();
        case.entry = Case::entry(
            json!({"type": "tcp", "host": "db.prod", "port": 443}),
            "blocked",
        );
        case.assert_problem("without recording");
    }

    #[test]
    fn control_must_be_recent_in_both_directions() {
        for (offset, word) in [(-3601, "before"), (3601, "after")] {
            let mut case = Case::new();
            case.entry["timestamp"]["seconds"] = json!(SECONDS + offset);
            case.assert_problem(word);
            case.control["maxAgeSeconds"] = json!(3601);
            assert_eq!(case.check().problem, None);
        }

        let mut case = Case::new();
        case.entry.as_object_mut().unwrap().remove("timestamp");
        case.assert_problem("no timestamp");
        let mut case = Case::new();
        case.result["data"] = json!({});
        case.assert_problem("no timestamp");
    }

    #[test]
    fn tcp_and_http_destinations_are_comparable() {
        let tcp = |host: &str, port: Value| json!({"type": "tcp", "host": host, "port": port});
        let http = |url: &str| json!({"type": "http", "url": url});

        for (own, control) in [
            (tcp("db.prod", json!(443)), http("https://db.prod/health")),
            (http("http://DB.prod."), tcp("db.prod", json!("80"))),
            (
                http("https://db.prod:8443/a"),
                http("http://user:pw@db.prod:8443/b?c"),
            ),
            (tcp("1.1.1.1", json!(443)), http("https://1.1.1.1")),
            (tcp("fd00:0::1", json!(443)), http("https://[fd00::1]")),
        ] {
            let case = Case::destinations(own.clone(), control.clone());
            assert_eq!(case.check().problem, None, "{own} {control}");
        }

        for (own, control) in [
            (tcp("db.prod", json!(443)), tcp("db.prod", json!(444))),
            (tcp("db.prod", json!(443)), tcp("db.staging", json!(443))),
            (tcp("db.prod", json!(443)), http("http://db.prod")),
            // A URL's userinfo is not its host.
            (
                tcp("db.prod", json!(443)),
                http("https://db.prod@evil.example"),
            ),
        ] {
            Case::destinations(own, control).assert_problem("but this rule checks");
        }
        Case::destinations(tcp("db.prod", json!(70000)), http("https://db.prod"))
            .assert_problem("could not be read");
    }

    #[test]
    fn destinations_that_depend_on_the_pod_are_rejected() {
        for host in ["localhost", "127.0.0.1", "::1", "0.0.0.0"] {
            let spec = json!({"type": "tcp", "host": host, "port": 1});
            Case::destinations(spec.clone(), spec).assert_problem("in every pod");
        }

        let spec = json!({"type": "tcp", "host": "db", "port": 1});
        let mut case = Case::destinations(spec.clone(), spec);
        assert_eq!(case.check().problem, None);
        case.control["namespace"] = json!("ns");
        assert_eq!(case.check().problem, None);
        case.control["namespace"] = json!("other");
        case.assert_problem("in each namespace");
    }

    #[test]
    fn evidence_outlives_later_runs_of_the_control() {
        let case = Case::new();
        let mut result = case.result.clone();
        case.check().apply(&mut result);
        let report = |generation: &str, seconds: i64, status: &str| -> DynamicObject {
            serde_json::from_value(json!({
                "metadata": {"annotations": {(SPEC_GENERATION_ANNOTATION): generation}},
                "results": [{
                    "policy": "blocked-db", "result": status, "timestamp": {"seconds": seconds},
                    "properties": {"control": result["control"].to_string()},
                }],
            }))
            .unwrap()
        };
        let accepted = |report: DynamicObject| {
            accepted_earlier(&case.result, "blocked-db", "7", Some(&report))
        };
        assert_eq!(
            accepted(report("7", SECONDS, "pass")),
            Some(result["control"].clone())
        );
        assert_eq!(accepted(report("6", SECONDS, "pass")), None);
        assert_eq!(accepted(report("7", SECONDS + 1, "pass")), None);
        assert_eq!(accepted(report("7", SECONDS, "error")), None);
        assert_eq!(
            accepted_earlier(&case.result, "blocked-db", "7", None),
            None
        );
    }
}
