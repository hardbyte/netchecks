//! `control` on a rule: evidence that a blocked destination is actually up.
//!
//! An `expected: fail` rule also passes when the destination is down. A control
//! names a rule of another NetworkAssertion that reaches the same destination
//! from somewhere that is allowed to, and the blocked result only counts if that
//! rule passed at about the same time.

use std::net::IpAddr;
use std::time::Duration;

use k8s_openapi::api::core::v1::{HostAlias, PodDNSConfig, PodSpec};
use kube::api::DynamicObject;
use kube::ResourceExt;
use serde::{Deserialize, Serialize};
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
    /// When the control failed to reach the same destination, if it did so within
    /// `maxAgeSeconds` of the blocked result.
    failed_at: Option<i64>,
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
            failed_at: None,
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

    /// Keep relying on evidence that was accepted earlier for the same result.
    ///
    /// The control may have run again since, too long after a result that isn't
    /// refreshed, but what it showed at the time still holds. That changes if the
    /// control has failed since then while it still says something about the result:
    /// the destination may have been down all along.
    pub fn or_earlier(self, earlier: Option<Map<String, Value>>) -> Self {
        let Some(earlier) = earlier.filter(|_| self.problem.is_some()) else {
            return self;
        };
        let accepted_at = earlier
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(parse_time);
        if self.failed_at.is_some() && self.failed_at > accepted_at {
            return self;
        }
        Self {
            problem: None,
            failed_at: None,
            evidence: earlier,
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
    verdict.problem =
        find_problem(control, own_namespace, result, target, report, &mut verdict).err();
    verdict
}

fn find_problem(
    control: &Control,
    own_namespace: &str,
    result: &Value,
    target: &NetworkAssertion,
    report: Option<&DynamicObject>,
    verdict: &mut Verdict,
) -> Result<(), String> {
    let evidence = &mut verdict.evidence;
    let name = &control.assertion;
    let rules = &target.spec.rules;
    let (position, rule) = only(
        rules
            .iter()
            .enumerate()
            .filter(|(_, rule)| rule.name == control.rule),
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
    // A report has one result per rule, in the same order. The names can differ,
    // because the probe fills in any templates in them.
    let entry = report.data["results"]
        .as_array()
        .filter(|entries| entries.len() == rules.len())
        .and_then(|entries| entries.get(position))
        .ok_or_else(|| format!("the PolicyReport of {name} doesn't have one result per rule"))?;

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
    let control_result = entry["result"].as_str().unwrap_or("unknown");
    let destination = Destination::from_spec(&embedded_json(&entry["properties"]["spec"]))
        // A probe that crashed doesn't report where it would have connected to.
        .map_err(|err| match control_result {
            "pass" => err,
            other => format!("the control's result is `{other}`"),
        })?;
    evidence.insert("destination".into(), json!(destination.to_string()));
    if !own_destination.is_same(&destination) {
        return Err(format!(
            "the control checks {destination}, but this rule checks {own_destination}"
        ));
    }
    let same_namespace = control
        .namespace
        .as_deref()
        .is_none_or(|namespace| namespace == own_namespace);
    let resolutions = [
        NameResolution::from_value(&result[NAME_RESOLUTION_PROPERTY])?,
        NameResolution::from_value(&embedded_json(
            &entry["properties"][NAME_RESOLUTION_PROPERTY],
        ))?,
    ];
    for destination in [&own_destination, &destination] {
        destination.check_shared(same_namespace, resolutions.each_ref())?;
    }

    let own_time = finished_at(result).ok_or("this result has no timestamp")?;
    let apart = checked_at.map(|control_time| own_time.abs_diff(control_time));
    // A custom validation pattern can pass without reaching the destination.
    let reached = embedded_json(&entry["properties"]["data"])["outcome"] == "reached";
    if control_result != "pass" || !reached {
        verdict.failed_at = checked_at.filter(|_| apart <= Some(control.max_age_seconds));
        return Err(match control_result {
            "pass" => {
                "the control passed without recording that it reached the destination".to_string()
            }
            other => format!("the control's result is `{other}`"),
        });
    }

    let (control_time, apart) = checked_at
        .zip(apart)
        .ok_or("the control's result has no timestamp")?;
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
pub fn embedded_json(property: &Value) -> Value {
    property
        .as_str()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or_default()
}

/// When a result in the probe's output was recorded, in seconds since the epoch.
fn finished_at(result: &Value) -> Option<i64> {
    parse_time(result["data"]["endTimestamp"].as_str()?)
}

fn parse_time(time: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(time)
        .ok()
        .map(|time| time.timestamp())
}

/// How soon to look at a control again after judging a result.
///
/// A control is another assertion, which doesn't trigger a reconcile of this one
/// when it gets a result.
pub fn recheck_after(control: &Control, result: &Value, now: i64) -> Option<Duration> {
    if result["control"]["satisfied"] != true {
        return Some(Duration::from_secs(60));
    }
    // Until then, a failure of the control still counts against the result.
    let expired = finished_at(result)
        .is_none_or(|time| now.saturating_sub(time) > control.max_age_seconds as i64);
    (!expired).then_some(Duration::from_secs(300))
}

/// Evidence for this same result that an earlier reconcile already accepted.
///
/// `policy` is what the PolicyReport calls the rule, which has any templates in
/// the rule's name filled in.
pub fn accepted_earlier(
    result: &Value,
    policy: &Value,
    generation: &str,
    own_report: Option<&DynamicObject>,
) -> Option<Map<String, Value>> {
    let report = own_report?;
    if report.annotations().get(SPEC_GENERATION_ANNOTATION)? != generation {
        return None;
    }
    let finished_at = finished_at(result)?;
    let entry = only(
        report.data["results"]
            .as_array()?
            .iter()
            .filter(|entry| entry["policy"] == *policy),
    )
    .ok()?;
    let evidence = embedded_json(&entry["properties"]["control"]);
    (entry["result"] == "pass"
        && entry["timestamp"]["seconds"] == finished_at
        && evidence["satisfied"] == true)
        .then(|| evidence.as_object().cloned())
        .flatten()
}

/// Property of a result that describes how its probe pod resolves names, if
/// that isn't the default way.
pub const NAME_RESOLUTION_PROPERTY: &str = "nameResolution";

/// The settings of a probe pod that affect what a hostname refers to.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct NameResolution {
    #[serde(skip_serializing_if = "Option::is_none")]
    dns_policy: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dns_config: Option<PodDNSConfig>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    host_aliases: Vec<HostAlias>,
}

impl NameResolution {
    pub fn of(pod: &PodSpec) -> Self {
        Self {
            // Kubernetes fills in the default.
            dns_policy: pod
                .dns_policy
                .clone()
                .filter(|policy| policy != "ClusterFirst"),
            dns_config: pod
                .dns_config
                .clone()
                .filter(|config| *config != PodDNSConfig::default()),
            host_aliases: pod.host_aliases.clone().unwrap_or_default(),
        }
    }

    fn from_value(value: &Value) -> Result<Self, String> {
        if value.is_null() {
            return Ok(Self::default());
        }
        Self::deserialize(value).map_err(|_| "the results have unknown DNS settings".to_string())
    }

    fn has_alias(&self, host: &str) -> bool {
        self.host_aliases
            .iter()
            .flat_map(|alias| alias.hostnames.iter().flatten())
            .any(|name| name.trim_end_matches('.').eq_ignore_ascii_case(host))
    }
}

/// Where a tcp or http check connects to.
#[derive(Debug)]
pub struct Destination {
    /// Without the dot at the end that makes a name fully qualified.
    host: String,
    port: u16,
    is_fully_qualified: bool,
}

impl Destination {
    /// Read the destination from the `spec` that the probe reports with a result.
    pub fn from_spec(spec: &Value) -> Result<Self, String> {
        let destination = match spec["type"].as_str() {
            Some("tcp") => spec["host"]
                .as_str()
                .map(str::to_string)
                .zip(match &spec["port"] {
                    Value::String(port) => port.parse().ok(),
                    port => port.as_u64().and_then(|port| port.try_into().ok()),
                }),
            Some("http") => spec["url"]
                .as_str()
                .and_then(|url| url::Url::parse(url).ok())
                .and_then(|url| {
                    url.host_str()
                        .map(str::to_string)
                        .zip(url.port_or_known_default())
                }),
            _ => None,
        };
        destination
            .map(|(host, port)| Self::new(&host, port))
            .ok_or_else(|| "a destination could not be read from the results".to_string())
    }

    fn new(host: &str, port: u16) -> Self {
        let host = host.trim().trim_start_matches('[').trim_end_matches(']');
        let name = host.trim_end_matches('.');
        Self {
            host: match parse_address(host) {
                Some(address) => address.to_string(),
                None => name.to_ascii_lowercase(),
            },
            port,
            is_fully_qualified: name.len() < host.len(),
        }
    }

    fn is_same(&self, other: &Self) -> bool {
        self.host == other.host && self.port == other.port
    }

    /// Whether connecting to it involves no name lookup.
    pub fn is_address(&self) -> bool {
        self.host.parse::<IpAddr>().is_ok()
    }

    /// Reject names and addresses that can mean something else in the other pod.
    pub fn check_shared(
        &self,
        same_namespace: bool,
        resolutions: [&NameResolution; 2],
    ) -> Result<(), String> {
        let address = self.host.parse::<IpAddr>().ok();
        let is_local = match address {
            Some(address) => address.is_loopback() || address.is_unspecified(),
            None => {
                self.host == "localhost"
                    || self.host.ends_with(".localhost")
                    // Kubernetes adds these to /etc/hosts
                    || self.host == "ip6-localhost"
                    || self.host == "ip6-loopback"
            }
        };
        if is_local {
            return Err(format!("{self} is a different destination in every pod"));
        }
        if address.is_some() {
            return Ok(());
        }

        if resolutions.iter().any(|dns| dns.has_alias(&self.host)) {
            return Err(format!(
                "\"{}\" is in the hostAliases of a probe pod, so it can be a different destination \
                 for each; use an IP address instead",
                self.host
            ));
        }
        let [own, control] = resolutions;
        if (&own.dns_policy, &own.dns_config) != (&control.dns_policy, &control.dns_config) {
            return Err(format!(
                "the two probe pods have different DNS settings, so \"{}\" can be a different \
                 destination for each; use an IP address instead",
                self.host
            ));
        }
        // Names are looked up in the pod's own namespace first. `db` finds a Service
        // there, and `db-0.db` a pod of a StatefulSet. Longer names can't.
        let is_relative = !self.is_fully_qualified && self.host.split('.').count() < 3;
        if is_relative && !same_namespace {
            return Err(format!(
                "\"{}\" can be a different destination in each namespace; use an IP address or a \
                 full name instead, such as \"<service>.<namespace>.svc\" or a name that ends \
                 with a dot",
                self.host
            ));
        }
        Ok(())
    }
}

/// Parse an IP address in any notation that connecting to it accepts, such as `127.1`.
fn parse_address(host: &str) -> Option<IpAddr> {
    host.parse()
        .ok()
        .or_else(|| match url::Host::parse(host) {
            Ok(url::Host::Ipv4(address)) => Some(IpAddr::V4(address)),
            _ => None,
        })
        .map(|address: IpAddr| address.to_canonical())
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
            self.check_against(json!([{"policy": "unrelated", "result": "fail"}, self.entry]))
        }

        fn check_against(&self, results: Value) -> Verdict {
            let report = serde_json::from_value(json!({
                "metadata": self.report_metadata,
                "results": results,
            }))
            .unwrap();
            check_control(
                &serde_json::from_value(self.control.clone()).unwrap(),
                "ns",
                &self.result,
                &assertion(
                    "up",
                    json!([
                        {"name": "unrelated", "type": "dns", "host": "db.prod"},
                        self.rule,
                    ]),
                ),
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

        let case = Case::new();
        for results in [json!([]), json!([case.entry]), json!(null)] {
            let problem = case.check_against(results).problem.unwrap();
            assert!(problem.contains("one result per rule"), "{problem}");
        }
    }

    #[test]
    fn control_rule_can_have_a_templated_name() {
        let mut case = Case::new();
        case.control["rule"] = json!("{{ 'db' }}");
        case.rule["name"] = json!("{{ 'db' }}");
        assert_eq!(case.check().problem, None);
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
        for host in [
            "localhost",
            "ip6-localhost",
            "127.0.0.1",
            "127.1",
            "0x7f.1",
            "2130706433",
            "::1",
            "::ffff:127.0.0.1",
            "0.0.0.0",
            "0",
        ] {
            let spec = json!({"type": "tcp", "host": host, "port": 1});
            Case::destinations(spec.clone(), spec).assert_problem("in every pod");
        }
    }

    #[test]
    fn names_relative_to_a_namespace_are_rejected_across_namespaces() {
        for (host, is_shared) in [
            ("db", false),
            ("db-0.db", false),
            ("example.com", false),
            ("example.com.", true),
            ("db.prod.svc", true),
            ("db.prod.svc.cluster.local", true),
            ("10.0.0.1", true),
            ("fd00::1", true),
        ] {
            let spec = json!({"type": "tcp", "host": host, "port": 1});
            let mut case = Case::destinations(spec.clone(), spec);
            assert_eq!(case.check().problem, None, "{host}");
            case.control["namespace"] = json!("ns");
            assert_eq!(case.check().problem, None, "{host}");
            case.control["namespace"] = json!("other");
            if is_shared {
                assert_eq!(case.check().problem, None, "{host}");
            } else {
                case.assert_problem("in each namespace");
            }
        }

        // Both have to be unambiguous.
        let spec = |host: &str| json!({"type": "tcp", "host": host, "port": 1});
        let mut case = Case::destinations(spec("example.com."), spec("example.com"));
        case.control["namespace"] = json!("other");
        case.assert_problem("in each namespace");
    }

    #[test]
    fn names_must_resolve_the_same_way_in_both_pods() {
        let resolution = |pod: Value| {
            let mut pod: Value = pod;
            pod["containers"] = json!([]);
            json!(NameResolution::of(&serde_json::from_value(pod).unwrap()))
        };
        assert_eq!(resolution(json!({"dnsPolicy": "ClusterFirst"})), json!({}));

        let alias =
            resolution(json!({"hostAliases": [{"ip": "10.0.0.1", "hostnames": ["DB.prod"]}]}));
        let other_alias =
            resolution(json!({"hostAliases": [{"ip": "10.0.0.1", "hostnames": ["cache"]}]}));
        let dns_policy = resolution(json!({"dnsPolicy": "Default"}));
        let dns_config = resolution(json!({"dnsConfig": {"nameservers": ["10.0.0.10"]}}));

        for (own, control, problem) in [
            (json!({}), json!({}), None),
            (other_alias, json!({}), None),
            (alias.clone(), alias.clone(), Some("hostAliases")),
            (json!({}), alias.clone(), Some("hostAliases")),
            (dns_policy.clone(), dns_policy.clone(), None),
            (dns_policy, json!({}), Some("DNS settings")),
            (dns_config.clone(), json!({}), Some("DNS settings")),
            (json!({"dnsPolicy": 1}), json!({}), Some("unknown DNS")),
        ] {
            let mut case = Case::new();
            case.result[NAME_RESOLUTION_PROPERTY] = own.clone();
            case.entry["properties"][NAME_RESOLUTION_PROPERTY] = json!(control.to_string());
            match problem {
                Some(problem) => case.assert_problem(problem),
                None => assert_eq!(case.check().problem, None, "{own} {control}"),
            }
        }

        // An address isn't looked up.
        let spec = json!({"type": "tcp", "host": "10.0.0.1", "port": 1});
        let mut case = Case::destinations(spec.clone(), spec);
        case.result[NAME_RESOLUTION_PROPERTY] = dns_config;
        assert_eq!(case.check().problem, None);
    }

    fn accepted(case: &Case) -> Map<String, Value> {
        let mut result = case.result.clone();
        case.check().apply(&mut result);
        assert_eq!(result["status"], "pass");
        result["control"].as_object().cloned().unwrap()
    }

    #[test]
    fn accepted_evidence_is_found_again_for_the_same_result() {
        let case = Case::new();
        let evidence = accepted(&case);
        let report = |generation: &str, seconds: i64, status: &str| -> DynamicObject {
            serde_json::from_value(json!({
                "metadata": {"annotations": {(SPEC_GENERATION_ANNOTATION): generation}},
                "results": [{
                    "policy": "blocked-db", "result": status, "timestamp": {"seconds": seconds},
                    "properties": {"control": json!(evidence).to_string()},
                }],
            }))
            .unwrap()
        };
        let find = |report: Option<DynamicObject>| {
            accepted_earlier(&case.result, &json!("blocked-db"), "7", report.as_ref())
        };
        assert_eq!(
            find(Some(report("7", SECONDS, "pass"))),
            Some(evidence.clone())
        );
        assert_eq!(find(Some(report("6", SECONDS, "pass"))), None);
        assert_eq!(find(Some(report("7", SECONDS + 1, "pass"))), None);
        assert_eq!(find(Some(report("7", SECONDS, "error"))), None);
        assert_eq!(find(None), None);
    }

    #[test]
    fn evidence_outlives_later_runs_unless_the_control_failed_in_time() {
        let evidence = accepted(&Case::new());
        // The control ran again, `offset` seconds after the blocked result.
        let check_again = |offset: i64, result: &str, outcome: &str| {
            let mut case = Case::new();
            case.entry["result"] = json!(result);
            case.entry["properties"]["data"] = json!(json!({"outcome": outcome}).to_string());
            case.entry["timestamp"]["seconds"] = json!(SECONDS + offset);
            case.check().or_earlier(Some(evidence.clone()))
        };
        assert_eq!(check_again(7200, "pass", "reached").evidence, evidence);
        assert_eq!(check_again(7200, "fail", "blocked").problem, None);
        assert_ne!(check_again(3600, "fail", "blocked").problem, None);
        assert_ne!(check_again(60, "error", "inconclusive").problem, None);
        assert_ne!(check_again(60, "pass", "blocked").problem, None);
        // This failure came before the evidence.
        assert_eq!(check_again(-120, "fail", "blocked").problem, None);
        // A newer success replaces the evidence.
        assert_ne!(check_again(60, "pass", "reached").evidence, evidence);

        // A crash says nothing about the destination.
        let mut crashed = Case::new();
        crashed.entry = Case::entry(json!({"type": "tcp"}), "");
        crashed.entry["result"] = json!("error");
        crashed.entry["timestamp"]["seconds"] = json!(SECONDS + 60);
        crashed.assert_problem("result is `error`");
        assert_eq!(
            crashed.check().or_earlier(Some(evidence.clone())).problem,
            None
        );

        // Neither does a result for another destination.
        let mut edited = Case::new();
        edited.entry = Case::entry(json!({"type": "tcp", "host": "x.y", "port": 1}), "blocked");
        edited.entry["result"] = json!("fail");
        assert_eq!(edited.check().or_earlier(Some(evidence)).problem, None);
        assert_ne!(edited.check().or_earlier(None).problem, None);
    }

    #[test]
    fn controls_are_looked_at_again_while_they_matter() {
        let control: Control =
            serde_json::from_value(json!({"assertion": "up", "rule": "db"})).unwrap();
        let mut result = Case::new().result;
        result["control"] = json!({"satisfied": false});
        let after = |result: &Value, age: i64| recheck_after(&control, result, SECONDS + age);
        assert_eq!(after(&result, 99999), Some(Duration::from_secs(60)));
        result["control"] = json!({"satisfied": true});
        assert_eq!(after(&result, 3600), Some(Duration::from_secs(300)));
        assert_eq!(after(&result, 3601), None);
    }
}
