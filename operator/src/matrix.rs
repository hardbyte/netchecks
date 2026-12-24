//! `NetworkMatrix`: which workloads can reach which destinations.
//!
//! This module has the resource and the rules for judging a round of checks. The
//! work in the cluster is in [`crate::matrix_reconciler`].

use chrono::{DateTime, Utc};
use kube::CustomResource;
use serde::{Deserialize, Serialize};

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
}

/// What a source's probe found out, in the order of the destinations.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum SourceResult {
    Observations(Vec<Observation>),
    /// Why there are none.
    Error(String),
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
    Warn,
    Error,
    Skip,
}

/// The result for one source and destination.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell<'a> {
    pub source: &'a str,
    pub destination: &'a str,
    pub result: CellResult,
    pub message: String,
    pub observation: Option<&'a Observation>,
}

/// Judge a round. `results` are in the order of the sources.
pub fn judge<'a>(spec: &'a NetworkMatrixSpec, results: &'a [SourceResult]) -> Vec<Cell<'a>> {
    let mut cells = Vec::new();
    for (i, destination) in spec.destinations.iter().enumerate() {
        for (source, result) in spec.sources.iter().zip(results) {
            let observation = match result {
                SourceResult::Observations(observations) => observations.get(i),
                SourceResult::Error(_) => None,
            };
            let (from, to) = (&source.name, &destination.name);
            let (result, message) = match (observation, result) {
                (None, SourceResult::Error(message)) => (CellResult::Error, message.clone()),
                (None, _) => (CellResult::Error, "The probe reported no result.".into()),
                (Some(observation), _) => match observation.outcome {
                    Outcome::Reached => (
                        CellResult::Warn,
                        format!("{from} can reach {to}. Nothing declares whether it should."),
                    ),
                    Outcome::Blocked => (CellResult::Skip, format!("{from} can't reach {to}.")),
                    Outcome::Inconclusive => (
                        CellResult::Skip,
                        format!(
                            "The check doesn't show whether {from} can reach {to}: {}",
                            observation.error.as_deref().unwrap_or("unknown error")
                        ),
                    ),
                },
            };
            cells.push(Cell {
                source: from,
                destination: to,
                result,
                message,
                observation,
            });
        }
    }
    cells
}

impl Summary {
    pub fn of(cells: &[Cell]) -> Self {
        let mut summary = Self::default();
        for cell in cells {
            match cell.result {
                CellResult::Warn => summary.warn += 1,
                CellResult::Error => summary.error += 1,
                CellResult::Skip => summary.skip += 1,
            }
        }
        summary
    }
}

/// The observations in the output of a probe that checked every destination.
pub fn parse_probe_output(output: &str, destinations: usize) -> SourceResult {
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
        SourceResult::Observations,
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
        error: error.map(|error| error.chars().take(200).collect()),
    })
}

/// The configuration of the probe that every source runs.
pub fn probe_config(spec: &NetworkMatrixSpec) -> serde_json::Value {
    let assertions: Vec<_> = spec
        .destinations
        .iter()
        .map(|destination| {
            // The probe checks a destination again if it is blocked and expected to
            // be. Only `data.outcome` is used, not whether the rule passes.
            let mut rule = serde_json::json!({
                "name": destination.name,
                "timeout": destination.timeout_seconds,
                "expected": "fail",
            });
            if let Some(tcp) = &destination.tcp {
                rule["type"] = "tcp".into();
                rule["host"] = tcp.host.clone().into();
                rule["port"] = tcp.port.into();
            } else if let Some(http) = &destination.http {
                rule["type"] = "http".into();
                rule["url"] = http.url.clone().into();
            }
            serde_json::json!({"name": destination.name, "rules": [rule]})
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
        SourceResult::Observations(
            outcomes
                .iter()
                .map(|outcome| Observation {
                    outcome: *outcome,
                    time: Some(1),
                    status_code: None,
                    error: None,
                })
                .collect(),
        )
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
        let result = parse_probe_output(&output.to_string(), 2);
        assert_eq!(
            json!(result),
            json!({"observations": [
                {
                    "outcome": "blocked",
                    "time": 1_767_225_600,
                    "error": "Connection timed out after 5s",
                },
                {"outcome": "reached", "statusCode": 503, "error": "HTTPError"},
            ]})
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
            let result = parse_probe_output(&output, 2);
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
}
