---
title: Check metrics
description: Alert on checks that fail and on checks that stopped running.
---

A failing check and a check that stopped running need different responses, but a report shows the last
result in both cases. The operator exports metrics for each rule of a scheduled `NetworkAssertion` that
tell them apart.

{% unreleased %}
These metrics are on `main` and not in a release yet.
{% /unreleased %}

---

## Enable the metrics

The operator sends metrics over OTLP when `OTEL_EXPORTER_OTLP_ENDPOINT` is set. To get them into
Prometheus, follow the
[OpenTelemetry Collector example](https://github.com/hardbyte/netchecks/tree/main/operator/examples/observability).

## Metrics

| Prometheus name | Value |
| --- | --- |
| `netchecks_check_status` | `1` for the current `status` and `0` for the others: `pass`, `fail`, `error` or `unknown` |
| `netchecks_check_last_run_timestamp_seconds` | When the probe that last checked the rule finished or crashed, as Unix time |
| `netchecks_check_last_success_timestamp_seconds` | When the rule last passed, as Unix time |
| `netchecks_check_last_duration_seconds` | How long the check took in its last run |

The labels are `assertion_namespace`, `name` (the `NetworkAssertion`) and `rule`. A template in a rule's name
is not filled in. A rule with `expected: fail` has the status `pass` when the destination is blocked as
expected.

If several rules in an assertion have the same name, they share one set of metrics, which shows the worst
result. Give each rule its own name.

## Example queries

Checks that are failing or inconclusive now:

```text
netchecks_check_status{status=~"fail|error"} == 1
```

Checks that have not run for an hour. Use a limit of a few times the schedule's interval, and a separate
query for assertions that run less often:

```text
time() - netchecks_check_last_run_timestamp_seconds{assertion_namespace="payments"} > 3600
```

Checks that have not passed for a day, whether they failed or did not run:

```text
time() - netchecks_check_last_success_timestamp_seconds > 86400
```

Checks that have no result for the current version of their assertion, because it is new or was edited:

```text
netchecks_check_status{status="unknown"} == 1
```

These queries return nothing if the operator itself is down, because its metrics end. Alert on that as well:

```text
absent(netchecks_check_status)
```

## What changes the values

| Event | `status` | Last run | Last success |
| --- | --- | --- | --- |
| The rule passes | `pass` | Updated | Updated |
| The rule fails or is inconclusive | `fail` or `error` | Updated | Unchanged |
| The probe crashes and its Job uses up its retries | `error` | Updated | Unchanged |
| The rule passed, but its [control](/docs/custom-validation-rules) no longer backs that up | `error` | Unchanged | Back to the time before |
| The probe can't start or hangs, and reaches its [deadline](/docs/probe-pods#settings-for-all-probes) | `error` | Unchanged | Unchanged |
| The assertion can't run, for example because its workload is missing | `error` | Unchanged | Unchanged |
| The assertion is edited | `unknown` until its next run | Unchanged | Unchanged |
| A scheduled run is missed | Unchanged | Unchanged | Unchanged |
| The operator restarts or reconciles again | Unchanged | Unchanged | Unchanged |

- **Never completed:** the status is `unknown`, and the other three metrics are absent.
- **Crashed probe:** the duration is absent until the next run that reports results.
- **Deleted assertion or rule:** its metrics end. The example collector keeps showing them for up to 5 minutes.
- **One-time assertions** have no metrics, because they aren't expected to run again. Their results are in the `PolicyReport`.
- **A `NetworkMatrix`** has no check metrics. See [its alerts](/docs/network-matrix#alerts).
- **An `AgentCheck`** has none either. See [its conditions](/docs/agent-check#conditions).

The metrics cover up to 5,000 rules in a cluster. The example collector accepts exports of up to 32 MiB.
With your own collector, raise `max_recv_msg_size_mib` of its gRPC receiver if you have thousands of rules,
because it refuses exports over 4 MiB by default and all metrics of the operator are then lost.

The same values are in the `status.checks` field of the `NetworkAssertion`:

```shell
kubectl get networkassertion my-assertion -o jsonpath='{.status.checks}'
```

## Related sources

- **`PolicyReport`** has the details of the latest results, such as the message and response data. Metrics
  that Kyverno Policy Reporter derives from it don't show whether a check is still running. See [Alerting](/docs/alerting).
- **Operator metrics** such as `netchecks_reconcile_total` show whether the operator works, not whether
  your checks pass. They are listed in the
  [Grafana dashboard's README](https://github.com/hardbyte/netchecks/blob/main/docs/grafana/README.md#metrics-reference).
