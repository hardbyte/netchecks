//! `NetworkMatrix`: which workloads can reach which destinations.
//!
//! This module has the resource and the rules for judging a round of checks. The
//! work in the cluster is in [`crate::matrix_reconciler`].

use chrono::{DateTime, Utc};
use kube::CustomResource;
use serde::{Deserialize, Serialize};

use crate::control::{self, NameResolution};
use crate::workload::WorkloadRef;

/// Spec of a NetworkMatrix.
///
/// The CRD in the Helm chart is written by hand. It rejects anything that these
/// types can't hold, so one bad object can't stop the operator from listing the rest.
#[derive(CustomResource, Debug, Clone, Default, Serialize, Deserialize)]
#[kube(
    group = "netchecks.io",
    version = "v1alpha1",
    kind = "NetworkMatrix",
    plural = "networkmatrices",
    status = "NetworkMatrixStatus",
    schema = "disabled"
)]
#[serde(rename_all = "camelCase")]
pub struct NetworkMatrixSpec {
    /// Cron schedule in UTC. Without one, a round only runs when the spec changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule: Option<String>,

    /// Don't start new rounds.
    #[serde(default)]
    pub suspend: bool,

    pub sources: Vec<Source>,

    pub destinations: Vec<Destination>,
}

/// A workload that connections are made as.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub name: String,
    pub namespace: String,
    pub workload_ref: WorkloadRef,
}

/// Something that every source tries to reach. Has either `tcp` or `http`.
///
/// The CRD makes sure that a source is listed only once, and that something can prove
/// that the destination is up if access is denied, unless `without_control` is set.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Destination {
    pub name: String,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tcp: Option<TcpTarget>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub http: Option<HttpTarget>,

    #[serde(default = "default_timeout_seconds")]
    pub timeout_seconds: u16,

    /// Sources that must reach the destination.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allow_from: Vec<String>,

    /// Sources that must not.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deny_from: Vec<String>,

    /// What applies to the other sources.
    #[serde(default)]
    pub unlisted_sources: UnlistedSources,

    /// Why nothing can prove that the destination is up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub without_control: Option<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub enum UnlistedSources {
    /// Report access without judging it.
    #[default]
    Report,
    Deny,
}

/// What is declared about a source and a destination.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Declared {
    Allowed,
    Denied,
    Nothing,
}

impl Destination {
    pub fn declared(&self, source: &str) -> Declared {
        let lists = |sources: &[String]| sources.iter().any(|name| name == source);
        if lists(&self.deny_from) {
            Declared::Denied
        } else if lists(&self.allow_from) {
            Declared::Allowed
        } else {
            match self.unlisted_sources {
                UnlistedSources::Report => Declared::Nothing,
                UnlistedSources::Deny => Declared::Denied,
            }
        }
    }

    /// The rule that a probe runs for this destination.
    fn rule(&self) -> serde_json::Value {
        // The probe checks a destination again if it is blocked and expected to
        // be. Only `data.outcome` is used, not whether the rule passes.
        let mut rule = serde_json::json!({
            "name": self.name,
            "timeout": self.timeout_seconds,
            "expected": "fail",
        });
        if let Some(tcp) = &self.tcp {
            rule["type"] = "tcp".into();
            rule["host"] = tcp.host.clone().into();
            rule["port"] = tcp.port.into();
        } else if let Some(http) = &self.http {
            rule["type"] = "http".into();
            rule["url"] = http.url.clone().into();
        }
        rule
    }
}

fn default_timeout_seconds() -> u16 {
    5
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TcpTarget {
    pub host: String,
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HttpTarget {
    pub url: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkMatrixStatus {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conditions: Vec<MatrixCondition>,

    /// The round that is running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current_round: Option<Round>,

    /// The latest round that has been judged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_round: Option<Round>,

    /// When the next round is due, or when the one that is running started.
    ///
    /// This stays in the past if rounds don't start or don't finish, so that an alert
    /// doesn't need to know the schedule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_round_time: Option<DateTime<Utc>>,

    /// Value of the annotation that asked for a round, when the latest one started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run_request: Option<String>,

    /// Number of checks in the last round by result.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<Summary>,
}

/// One check of every destination from every source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Round {
    pub start_time: DateTime<Utc>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_time: Option<DateTime<Utc>>,

    /// Identifies the sources and destinations that the round is for.
    pub spec_hash: String,
}

impl Round {
    /// Tells the Jobs of this round apart from those of others.
    pub fn id(&self) -> String {
        format!("{}-{}", self.start_time.timestamp(), self.spec_hash)
    }
}

/// `metav1.Condition`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MatrixCondition {
    #[serde(rename = "type")]
    pub condition_type: String,
    pub status: String,
    pub reason: String,
    pub message: String,
    pub last_transition_time: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub observed_generation: Option<i64>,
}

/// All counts are always there, so that they can be compared and shown as columns.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Summary {
    pub pass: usize,
    pub fail: usize,
    pub warn: usize,
    pub error: usize,
    pub skip: usize,
    /// How many of `pass` are about a blocked connection that could have another cause.
    #[serde(default)]
    pub unproven: usize,
}

/// What a source's probe found out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceResult {
    Observed(Observations),
    /// Why there are no observations.
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observations {
    /// In the order of the destinations.
    pub destinations: Vec<Observation>,

    /// How the probe looked up names, to tell whether a name meant the same for
    /// another source.
    #[serde(default)]
    pub name_resolution: NameResolution,
}

/// The result of trying to reach a destination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Observation {
    pub outcome: Outcome,

    /// When the check ended, in seconds since the epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time: Option<i64>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,

    /// Set if the first attempt was blocked and this is the outcome of the second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempts: Option<u8>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `data.outcome` in the output of a probe.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Outcome {
    Reached,
    Blocked,
    Inconclusive,
}

/// A result in the vocabulary of a ClusterPolicyReport.
#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CellResult {
    Pass,
    Fail,
    Warn,
    Error,
    Skip,
}

/// The result for one source and destination.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell<'a> {
    pub source: &'a str,
    pub destination: &'a str,
    pub declared: Declared,
    pub result: CellResult,
    pub message: String,
    /// Another source that reached the destination, for access that must be blocked.
    pub proven_by: Option<&'a str>,
    /// Why a `pass` for access that must be blocked could have another cause.
    pub unproven: Option<String>,
    pub observation: Option<&'a Observation>,
}

/// Judge a round. `results` are in the order of the sources.
pub fn judge<'a>(spec: &'a NetworkMatrixSpec, results: &'a [SourceResult]) -> Vec<Cell<'a>> {
    let mut cells = Vec::new();
    for destination in 0..spec.destinations.len() {
        for source in 0..spec.sources.len().min(results.len()) {
            cells.push(judge_cell(spec, results, source, destination));
        }
    }
    cells
}

fn judge_cell<'a>(
    spec: &'a NetworkMatrixSpec,
    results: &'a [SourceResult],
    source: usize,
    destination: usize,
) -> Cell<'a> {
    let from = spec.sources[source].name.as_str();
    let to = &spec.destinations[destination];
    let mut cell = Cell {
        source: from,
        destination: &to.name,
        declared: to.declared(from),
        result: CellResult::Error,
        message: String::new(),
        proven_by: None,
        unproven: None,
        observation: None,
    };
    let observations = match &results[source] {
        SourceResult::Observed(observations) => observations,
        SourceResult::Error(message) => {
            cell.message = message.clone();
            return cell;
        }
    };
    let Some(observation) = observations.destinations.get(destination) else {
        cell.message = "The probe reported no result.".into();
        return cell;
    };
    cell.observation = Some(observation);

    let to_name = &to.name;
    let error = observation.error.as_deref().unwrap_or("unknown error");
    let inconclusive =
        format!("The check doesn't show whether {from} can reach {to_name}: {error}");
    (cell.result, cell.message) = match (cell.declared, observation.outcome) {
        (Declared::Allowed, Outcome::Reached) => (
            CellResult::Pass,
            format!("{from} can reach {to_name}, as declared."),
        ),
        (Declared::Allowed, Outcome::Blocked) => (
            CellResult::Fail,
            format!("{from} can't reach {to_name}, but should: {error}"),
        ),
        (Declared::Allowed, Outcome::Inconclusive) => (CellResult::Fail, inconclusive),
        (Declared::Denied, Outcome::Reached) => (
            CellResult::Fail,
            format!("{from} can reach {to_name}, but must not."),
        ),
        (Declared::Denied, Outcome::Inconclusive) => (CellResult::Error, inconclusive),
        (Declared::Denied, Outcome::Blocked) => {
            let blocked = format!("{from} can't reach {to_name}, as declared.");
            match (
                find_proof(spec, results, source, destination),
                &to.without_control,
            ) {
                (Ok(proof), _) => {
                    cell.proven_by = Some(proof);
                    if !shows_working_network(spec, observations) {
                        cell.unproven = Some(format!(
                            "{from} reached nothing in this round, so its own network could be the \
                             cause."
                        ));
                    }
                    (CellResult::Pass, blocked)
                }
                (Err(_), Some(reason)) => {
                    cell.unproven = Some(reason.clone());
                    (CellResult::Pass, blocked)
                }
                (Err(problem), None) => (
                    CellResult::Error,
                    format!("{from} can't reach {to_name}, but {problem}."),
                ),
            }
        }
        (Declared::Nothing, Outcome::Reached) => (
            CellResult::Warn,
            format!("{from} can reach {to_name}. Nothing declares whether it should."),
        ),
        (Declared::Nothing, Outcome::Blocked) => {
            (CellResult::Skip, format!("{from} can't reach {to_name}."))
        }
        (Declared::Nothing, Outcome::Inconclusive) => (CellResult::Skip, inconclusive),
    };
    cell
}

/// Another source that reached the destination, which shows that it is up.
///
/// Any will do, since a network policy is the only difference that matters between
/// them. Returns why there is none otherwise.
fn find_proof<'a>(
    spec: &'a NetworkMatrixSpec,
    results: &'a [SourceResult],
    source: usize,
    destination: usize,
) -> Result<&'a str, String> {
    let blocked = &spec.sources[source];
    let SourceResult::Observed(own) = &results[source] else {
        return Err("it has no results".into());
    };
    let target = control::Destination::from_spec(&spec.destinations[destination].rule())?;

    let mut problem = None;
    for (other, result) in spec.sources.iter().zip(results) {
        let SourceResult::Observed(observations) = result else {
            continue;
        };
        let observation = observations.destinations.get(destination);
        if observation.is_none_or(|observation| observation.outcome != Outcome::Reached) {
            continue;
        }
        match target.check_shared(
            other.namespace == blocked.namespace,
            [&own.name_resolution, &observations.name_resolution],
        ) {
            Ok(()) => return Ok(&other.name),
            Err(err) => {
                problem.get_or_insert(format!(
                    "that {} did doesn't show that it is blocked: {err}",
                    other.name
                ));
            }
        }
    }
    Err(problem
        .unwrap_or_else(|| "no source did in this round, so the destination could be down".into()))
}

/// Whether anything suggests that the pod of a source had a network at all.
///
/// A blocked connection to a name does, because the name was looked up first.
fn shows_working_network(spec: &NetworkMatrixSpec, observations: &Observations) -> bool {
    let checks = spec.destinations.iter().zip(&observations.destinations);
    checks
        .into_iter()
        .any(|(destination, observation)| match observation.outcome {
            Outcome::Reached => true,
            Outcome::Blocked => control::Destination::from_spec(&destination.rule())
                .is_ok_and(|destination| !destination.is_address()),
            Outcome::Inconclusive => false,
        })
}

impl Summary {
    pub fn of(cells: &[Cell]) -> Self {
        let mut summary = Self::default();
        for cell in cells {
            summary.unproven += usize::from(cell.unproven.is_some());
            match cell.result {
                CellResult::Pass => summary.pass += 1,
                CellResult::Fail => summary.fail += 1,
                CellResult::Warn => summary.warn += 1,
                CellResult::Error => summary.error += 1,
                CellResult::Skip => summary.skip += 1,
            }
        }
        summary
    }
}

/// The observations in the output of a probe that checked every destination.
pub fn parse_probe_output(
    output: &str,
    destinations: usize,
    name_resolution: NameResolution,
) -> SourceResult {
    let output: serde_json::Value = match serde_json::from_str(output) {
        Ok(output) => output,
        Err(err) => {
            return SourceResult::Error(format!("The output of the probe is not JSON: {err}"));
        }
    };
    let assertions = output["assertions"].as_array().map(Vec::as_slice);
    let assertions = assertions.unwrap_or_default();
    if assertions.len() != destinations {
        return SourceResult::Error(format!(
            "The probe reported a result for {} of {destinations} destinations.",
            assertions.len()
        ));
    }
    let observations = assertions
        .iter()
        .map(|assertion| parse_observation(&assertion["results"][0]["data"]))
        .collect::<Option<Vec<_>>>();
    observations.map_or_else(
        || {
            SourceResult::Error(
                "The probe doesn't report whether it reached a destination. Its image may be \
                 older than the operator."
                    .into(),
            )
        },
        |destinations| {
            SourceResult::Observed(Observations {
                destinations,
                name_resolution,
            })
        },
    )
}

fn parse_observation(data: &serde_json::Value) -> Option<Observation> {
    // The text of an HTTP exception has the URL, which can contain a secret.
    let error = data["exception-type"]
        .as_str()
        .or_else(|| data["error"].as_str());
    Some(Observation {
        outcome: Outcome::deserialize(&data["outcome"]).ok()?,
        time: data["endTimestamp"]
            .as_str()
            .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
            .map(|time| time.timestamp()),
        status_code: data["status-code"]
            .as_u64()
            .and_then(|code| code.try_into().ok()),
        attempts: data["attempts"]
            .as_u64()
            .and_then(|attempts| attempts.try_into().ok()),
        error: error.map(|error| error.chars().take(200).collect()),
    })
}

/// The configuration of the probe that every source runs.
pub fn probe_config(spec: &NetworkMatrixSpec) -> serde_json::Value {
    let assertions: Vec<_> = spec
        .destinations
        .iter()
        .map(|destination| {
            serde_json::json!({"name": destination.name, "rules": [destination.rule()]})
        })
        .collect();
    serde_json::json!({ "assertions": assertions })
}

/// Identifies the part of the spec that a round depends on, so that changing the
/// schedule doesn't make its results outdated.
pub fn spec_hash(spec: &NetworkMatrixSpec) -> String {
    short_hash(&serde_json::json!([spec.sources, spec.destinations]).to_string())
}

/// FNV-1a. The hash has to stay the same between versions of the operator, which
/// the standard library's doesn't promise.
pub fn short_hash(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

#[cfg(test)]
pub mod tests {
    use serde_json::json;

    use super::*;

    pub fn spec() -> NetworkMatrixSpec {
        let source = |name: &str| {
            json!({
                "name": name,
                "namespace": "shop",
                "workloadRef": {"kind": "Deployment", "name": name},
            })
        };
        serde_json::from_value(json!({
            "sources": [source("storefront"), source("orders")],
            "destinations": [
                {"name": "db", "tcp": {"host": "db.data.svc", "port": 5432}},
                {
                    "name": "payments",
                    "http": {"url": "http://payments.payments.svc/healthz"},
                    "timeoutSeconds": 9,
                },
            ],
        }))
        .unwrap()
    }

    pub fn observed(outcomes: &[Outcome]) -> SourceResult {
        SourceResult::Observed(Observations {
            destinations: outcomes
                .iter()
                .map(|outcome| Observation {
                    outcome: *outcome,
                    time: Some(1),
                    status_code: None,
                    attempts: None,
                    error: None,
                })
                .collect(),
            name_resolution: NameResolution::default(),
        })
    }

    #[test]
    fn a_survey_reports_access_without_failing() {
        let spec = spec();
        let results = [
            observed(&[Outcome::Reached, Outcome::Blocked]),
            observed(&[Outcome::Inconclusive, Outcome::Reached]),
        ];
        let cells = judge(&spec, &results);
        let results: Vec<_> = cells
            .iter()
            .map(|cell| (cell.destination, cell.source, cell.result))
            .collect();
        assert_eq!(
            results,
            [
                ("db", "storefront", CellResult::Warn),
                ("db", "orders", CellResult::Skip),
                ("payments", "storefront", CellResult::Skip),
                ("payments", "orders", CellResult::Warn),
            ]
        );
        let summary = Summary::of(&cells);
        assert_eq!((summary.warn, summary.skip), (2, 2));
    }

    #[test]
    fn a_source_without_results_is_an_error_for_every_destination() {
        let spec = spec();
        let results = [
            SourceResult::Error("why".into()),
            observed(&[Outcome::Blocked, Outcome::Blocked]),
        ];
        let cells = judge(&spec, &results);
        assert_eq!(Summary::of(&cells).error, 2);
        assert_eq!(cells[0].message, "why");
    }

    #[test]
    fn probe_output_becomes_observations_without_response_data() {
        let output = json!({"assertions": [
            {"name": "db", "results": [{"status": "pass", "data": {
                "outcome": "blocked",
                "connected": false,
                "attempts": 2,
                "error": "Connection timed out after 5s",
                "endTimestamp": "2026-01-01T00:00:00.5+00:00",
            }}]},
            {"name": "payments", "results": [{"status": "fail", "data": {
                "outcome": "reached",
                "status-code": 503,
                "headers": {"Set-Cookie": "secret"},
                "body": "secret",
                "exception-type": "HTTPError",
                "exception": "503 Server Error for url: http://payments?token=secret",
            }}]},
        ]});
        let result = parse_probe_output(&output.to_string(), 2, NameResolution::default());
        assert_eq!(
            json!(result),
            json!({"observed": {
                "destinations": [
                    {
                        "outcome": "blocked",
                        "time": 1_767_225_600,
                        "attempts": 2,
                        "error": "Connection timed out after 5s",
                    },
                    {"outcome": "reached", "statusCode": 503, "error": "HTTPError"},
                ],
                "nameResolution": {},
            }})
        );
    }

    #[test]
    fn unexpected_probe_output_is_an_error() {
        let result = |data: serde_json::Value| json!({"results": [{"data": data}]});
        let complete = result(json!({"outcome": "reached"}));
        for output in [
            String::new(),
            json!({}).to_string(),
            json!({"assertions": [complete]}).to_string(),
            // From a probe image without `data.outcome`
            json!({"assertions": [complete, result(json!({"connected": true}))]}).to_string(),
            json!({"assertions": [complete, result(json!({"outcome": "new"}))]}).to_string(),
        ] {
            let result = parse_probe_output(&output, 2, NameResolution::default());
            assert!(matches!(result, SourceResult::Error(_)), "{output}");
        }
    }

    #[test]
    fn every_destination_becomes_a_rule_that_is_repeated_when_blocked() {
        assert_eq!(
            probe_config(&spec()),
            json!({"assertions": [
                {"name": "db", "rules": [{
                    "name": "db", "type": "tcp", "host": "db.data.svc", "port": 5432,
                    "timeout": 5, "expected": "fail",
                }]},
                {"name": "payments", "rules": [{
                    "name": "payments", "type": "http",
                    "url": "http://payments.payments.svc/healthz",
                    "timeout": 9, "expected": "fail",
                }]},
            ]})
        );
    }

    #[test]
    fn only_sources_and_destinations_make_results_outdated() {
        let mut spec = spec();
        let hash = spec_hash(&spec);
        spec.schedule = Some("@hourly".into());
        spec.suspend = true;
        assert_eq!(spec_hash(&spec), hash);
        spec.destinations[0].timeout_seconds = 6;
        assert_ne!(spec_hash(&spec), hash);
        // Test vector of FNV-1a
        assert_eq!(short_hash("a"), "af63dc4c8601ec8c");
    }

    /// The results of the three sources for one destination, in order.
    fn judge_one(destination: serde_json::Value, results: &[SourceResult]) -> Vec<CellResult> {
        let spec = declared(destination);
        judge(&spec, results)
            .iter()
            .map(|cell| cell.result)
            .collect()
    }

    /// Sources `a` and `b` are in namespace `x`, and `c` is in `y`.
    fn declared(mut destination: serde_json::Value) -> NetworkMatrixSpec {
        if destination["tcp"].is_null() {
            destination["tcp"] = json!({"host": "db.data.svc", "port": 5432});
        }
        destination["name"] = json!("db");
        let source = |name: &str, namespace: &str| {
            json!({
                "name": name,
                "namespace": namespace,
                "workloadRef": {"kind": "Deployment", "name": name},
            })
        };
        serde_json::from_value(json!({
            "sources": [source("a", "x"), source("b", "x"), source("c", "y")],
            "destinations": [destination],
        }))
        .unwrap()
    }

    const REACHED: &[Outcome] = &[Outcome::Reached];
    const BLOCKED: &[Outcome] = &[Outcome::Blocked];
    const INCONCLUSIVE: &[Outcome] = &[Outcome::Inconclusive];

    #[test]
    fn declared_access_is_judged_and_the_rest_reported() {
        let judge = |destination: serde_json::Value, outcomes: [&[Outcome]; 3]| {
            judge_one(destination, &outcomes.map(observed))
        };
        use CellResult::*;

        let listed = json!({"allowFrom": ["a"], "denyFrom": ["b"]});
        assert_eq!(
            judge(listed.clone(), [REACHED, BLOCKED, REACHED]),
            [Pass, Pass, Warn]
        );
        assert_eq!(
            judge(listed.clone(), [BLOCKED, REACHED, BLOCKED]),
            [Fail, Fail, Skip]
        );
        assert_eq!(judge(listed, [INCONCLUSIVE; 3]), [Fail, Error, Skip]);

        let closed = json!({"allowFrom": ["a"], "unlistedSources": "Deny"});
        assert_eq!(
            judge(closed.clone(), [REACHED, BLOCKED, REACHED]),
            [Pass, Pass, Fail]
        );
        // A destination that is down looks blocked to everyone.
        assert_eq!(judge(closed, [BLOCKED; 3]), [Fail, Error, Error]);
    }

    #[test]
    fn one_broken_source_does_not_take_the_proof_away() {
        let spec = declared(json!({"allowFrom": ["a", "b"], "denyFrom": ["c"]}));
        let results = [observed(BLOCKED), observed(REACHED), observed(BLOCKED)];
        let cells = judge(&spec, &results);
        assert_eq!(cells[0].result, CellResult::Fail);
        assert_eq!(cells[2].result, CellResult::Pass);
        assert_eq!(cells[2].proven_by, Some("b"));

        let results = [
            SourceResult::Error("crashed".into()),
            observed(REACHED),
            observed(BLOCKED),
        ];
        assert_eq!(judge(&spec, &results)[2].proven_by, Some("b"));
    }

    #[test]
    fn a_name_that_can_differ_between_sources_proves_nothing() {
        let destination = |host| {
            json!({
                "tcp": {"host": host, "port": 1},
                "allowFrom": ["a"],
                "unlistedSources": "Deny",
            })
        };
        let results = [observed(REACHED), observed(BLOCKED), observed(BLOCKED)];
        use CellResult::*;
        // In the namespace of `a`, `db` is the same Service, but not in that of `c`.
        assert_eq!(judge_one(destination("db"), &results), [Pass, Pass, Error]);
        assert_eq!(
            judge_one(destination("10.0.0.1"), &results),
            [Pass, Pass, Pass]
        );

        let mut results = results;
        if let SourceResult::Observed(observations) = &mut results[1] {
            observations.name_resolution =
                serde_json::from_value(json!({"dnsPolicy": "Default"})).unwrap();
        }
        assert_eq!(
            judge_one(destination("db.data.svc"), &results),
            [Pass, Error, Pass]
        );
        assert_eq!(
            judge_one(destination("10.0.0.1"), &results),
            [Pass, Pass, Pass]
        );
    }

    #[test]
    fn a_pass_says_whether_something_else_could_be_the_cause() {
        let unproven = |spec: &NetworkMatrixSpec, results: &[SourceResult]| {
            let cells = judge(spec, results);
            assert!(cells.iter().all(|cell| cell.result == CellResult::Pass));
            Summary::of(&cells).unproven
        };
        let address = json!({"host": "169.254.169.254", "port": 80});
        let nobody = declared(json!({
            "tcp": address,
            "unlistedSources": "Deny",
            "withoutControl": "Nothing may reach it.",
        }));
        assert_eq!(unproven(&nobody, &[BLOCKED; 3].map(observed)), 3);

        // Nothing shows that the pods of `b` and `c` had a network.
        let mut one = declared(json!({
            "tcp": address,
            "allowFrom": ["a"],
            "unlistedSources": "Deny",
        }));
        let results = [REACHED, BLOCKED, BLOCKED].map(observed);
        assert_eq!(unproven(&one, &results), 2);

        // With a name, looking it up shows that.
        one.destinations[0].tcp.as_mut().unwrap().host = "db.data.svc".into();
        assert_eq!(unproven(&one, &results), 0);
    }
}
