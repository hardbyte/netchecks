---
title: Network matrix
description: Check which workloads can reach which destinations, and which must not.
---

A `NetworkMatrix` lists workloads and destinations. Netchecks tries to reach every destination as every workload,
and reports which ones it reached. You then declare which access is right, one destination at a time, until everything
else has to be blocked.

{% before version="0.11.0" %}
There is no `NetworkMatrix` resource.
{% /before %}

---

## Survey your cluster

The [`netcheck` command line tool](https://github.com/hardbyte/netchecks#netcheck-command-line-tool) can write a first
matrix, with every Deployment, StatefulSet and DaemonSet as a source, and every TCP port of a Service as a destination:

```shell
kubectl get deployments,statefulsets,daemonsets,services -A -o json \
  | netcheck matrix new shop -n storefront -n orders > shop.yaml
```

It reads JSON and doesn't need access to the cluster. Remove what you don't want to check, and add destinations outside
of these namespaces, for example:

```yaml
apiVersion: netchecks.io/v1alpha1
kind: NetworkMatrix
metadata:
  name: shop
spec:
  schedule: "*/15 * * * *"
  sources:
    - name: storefront
      namespace: storefront
      workloadRef: {kind: Deployment, name: storefront}
    - name: reports
      namespace: analytics
      workloadRef: {kind: StatefulSet, name: reports}
  destinations:
    - name: orders-db
      tcp: {host: db.orders.svc, port: 5432}
    - name: payments-api
      http: {url: "http://payments.payments.svc/healthz"}
    - name: cloud-metadata
      tcp: {host: 169.254.169.254, port: 80}
```

A round of checks runs as soon as you create the matrix or change its sources or destinations, and then on the
schedule. See whether it has finished, then read the results:

```shell
kubectl get networkmatrix shop
kubectl get clusterpolicyreport shop -o json | netcheck matrix show
```

```text
Checks started at 2026-01-15 09:00 UTC

            orders-db  payments-api  cloud-metadata
storefront  reached    reached       reached
reports     blocked    reached       reached
```

`unclear` means that the check was inconclusive. In the report, each result has the destination as its `policy` and the
source as its `rule`:

| Result | Meaning |
| --- | --- |
| `warn` | The source reached the destination. Nothing declares whether it should |
| `skip` | The source didn't reach the destination, or the check was inconclusive, for example because the name doesn't resolve. `properties.outcome` is `blocked` or `inconclusive` |
| `error` | There is no result for this source. The message says why |

A survey never reports `fail`. A `skip` isn't proof that a network policy blocks the source: the destination could also
be down.

Use names that mean the same in every namespace, such as `db.orders.svc`. Each workload would look for `db` in its own
namespace.

## Declare access

Decide for each `warn` whether the source should have access, and add it to one of the lists of the destination:

```yaml
    - name: payments-api
      http: {url: "http://payments.payments.svc/healthz"}
      allowFrom: [storefront]
      denyFrom: [reports]
```

- Sources in `allowFrom` must reach the destination.
- Sources in `denyFrom` must not.
- Other sources are reported as before, and don't affect whether the matrix passes.

To start from the access that exists today, let `netcheck` add every `warn` of the last round to `allowFrom`. It prints
the changed manifest and doesn't touch the cluster:

```shell
kubectl get networkmatrix/shop clusterpolicyreport/shop -o json \
  | netcheck matrix baseline > shop.yaml
```

Review each source before you apply the file. The survey can't tell access that a workload needs from access that
nobody has blocked yet, and access is missing if the destination was down.

## Close a destination

When a destination has no more `warn` results, or only ones that shouldn't be there, turn on `Deny` for it:

```yaml
    - name: orders-db
      tcp: {host: db.orders.svc, port: 5432}
      allowFrom: [storefront]
      unlistedSources: Deny
```

Every source that isn't in `allowFrom` must now be blocked. That includes sources you add to the matrix later. It only
applies to workloads in `sources`. The `SourcesComplete` condition names the other Deployments, StatefulSets and
DaemonSets in the same namespaces, so that you can add them:

```shell
kubectl get networkmatrix shop \
  -o jsonpath='{.status.conditions[?(@.type=="SourcesComplete")].message}'
```

It doesn't include workloads that use the host's network, other kinds of pods such as those of a CronJob, or namespaces
without a source.

## Check again now

To run a round without waiting for the schedule, for example after you change a network policy, set an annotation to a
new value:

```shell
kubectl annotate networkmatrix shop --overwrite netchecks.io/run-requested-at="$(date +%s)"
```

If a round is running, another one starts when it has finished, since the first could have missed your change. The
request waits while the matrix is suspended. `status.lastRunRequest` has the value for which the latest round started.

## How results are judged

| Declared | Observed | Result |
| --- | --- | --- |
| Allowed | Reached | `pass` |
| Allowed | Not reached, or inconclusive | `fail` |
| Denied | Reached | `fail` |
| Denied | Blocked, and another source reached the destination | `pass` |
| Denied | Blocked, and no other source reached the destination | `error` |
| Denied | Blocked, with `withoutControl` | `pass`, counted as unproven |
| Denied | Inconclusive | `error` |
| Nothing | Reached | `warn` |
| Nothing | Not reached, or inconclusive | `skip` |

### Proof that a blocked destination is up

A destination that is down looks the same as one that is blocked. A denied source therefore only passes if another
source reached the destination in the same round. `properties.provenBy` names that source. If one of several allowed
sources is broken, the others still count as proof.

The two sources must mean the same destination. If the host is a name, they need the same DNS settings, and a name with
fewer than three parts, such as `example.com`, only counts between sources in the same namespace. Write it with a dot at
the end (`example.com.`), or use an IP address.

If nothing may reach a destination, no source can prove that it is up. Say so in `withoutControl`:

```yaml
    - name: cloud-metadata
      tcp: {host: 169.254.169.254, port: 80}
      unlistedSources: Deny
      withoutControl: No workload in this cluster may reach it.
```

Denied sources then pass, and `status.summary.unproven` counts them. It also counts a pass if the source reached nothing
at all in the round and never looked up a name, because its pod might not have had a working network.

## Spec

| Field | Description | Default |
| --- | --- | --- |
| `schedule` | When to run further rounds, in cron format and UTC | Only after a change or a request |
| `suspend` | Don't start new rounds | `false` |
| `sources[].name` | Name of the source in the results | Required |
| `sources[].namespace` | Namespace of the workload | Required |
| `sources[].workloadRef` | The `kind` (`Deployment`, `StatefulSet` or `DaemonSet`) and `name` of the workload | Required |
| `destinations[].name` | Name of the destination in the results | Required |
| `destinations[].tcp` | The `host` and `port` to open a connection to | `tcp` or `http` is required |
| `destinations[].http` | The `url` to send a GET request to. Any response counts as reached, including errors | `tcp` or `http` is required |
| `destinations[].timeoutSeconds` | How long to wait for the destination, from 1 to 60 | `5` |
| `destinations[].allowFrom` | Names of the sources that must reach the destination | None |
| `destinations[].denyFrom` | Names of sources that must not reach it | None |
| `destinations[].unlistedSources` | What applies to the other sources: `Report` or `Deny` | `Report` |
| `destinations[].withoutControl` | Why nothing can show that the destination is up. Required to deny access without a source in `allowFrom` | None |

A matrix can have up to 50 sources and 50 destinations, and at most 1,000 combinations of them.

Don't put a password or token in a `url`. It isn't copied to the results, but anyone who can read the matrix or the
probe pods can see it.

## How a round works

The operator starts one probe pod per source, in the namespace of the workload. The pod gets the same labels, service
account name and other network settings as with
[`workloadRef` in a NetworkAssertion](/docs/probe-pods#copying-from-a-workload), and the same
[effects on other selectors](/docs/probe-pods#other-selectors) apply while it runs. The token of the service account
isn't mounted.

Destinations that were blocked are checked again at the end of the run, because network plugins can be slow to apply
the rules that allow a new pod's traffic. `properties.attempts` is `2` for those. All the results are published together when every source has finished.

The Jobs of the last round are kept so that you can read the logs of their pods:

```shell
kubectl get jobs -A -l netchecks.io/matrix=shop
```

If a round takes longer than the interval of the schedule, the next one starts at the first scheduled time after it
has finished.

A source has no results if its workload doesn't exist, uses the host's network, or if the probe can't run in its
namespace, for example because of a resource quota. The other sources still get theirs. This is only tried again in
the next round. [Start one](#check-again-now) once you have fixed the cause.

## Conditions

| Condition | Status |
| --- | --- |
| `Ready` | `True` if the last round has results for every source. `False` if some have none, the schedule is invalid or the report can't be written. `Unknown` before the first round of a new or changed matrix has finished |
| `Verified` | `True` if every declared check passed. `False` if one failed. `Unknown` if none failed but some are an `error`, or if nothing is declared |
| `UndeclaredAccess` | `True` if a source reached a destination and nothing declares whether it should. `Unknown` if none did, but some of these checks have no result or were inconclusive, for example because the name didn't resolve |
| `SourcesComplete` | `True` if every Deployment, StatefulSet and DaemonSet in the namespaces of the sources is a source, except those that use the host's network. Updated at the end of each round |

`status.summary` has the number of results of each kind in the last round.

`status.nextRoundTime` is when the next round is due. While a round is running, it is when that round started.

## Alerts

Once a matrix is closed, alert if `Verified` isn't `True`. Until then, watch `UndeclaredAccess` for access that you
didn't know about.

That isn't enough on its own. If the operator stops, `Verified` keeps the value of the last round. Also alert if
`nextRoundTime` is long ago. Read both from the status of the matrix, not from the operator, so that the alert works
when the operator doesn't. [kube-state-metrics](https://github.com/kubernetes/kube-state-metrics) can do that with this
configuration:

```yaml
kind: CustomResourceStateMetrics
spec:
  resources:
    - groupVersionKind: {group: netchecks.io, version: v1alpha1, kind: NetworkMatrix}
      metricNamePrefix: netchecks_matrix
      labelsFromPath:
        matrix: [metadata, name]
      metrics:
        - name: condition
          help: Whether a condition of a NetworkMatrix is True
          each:
            type: Gauge
            gauge:
              path: [status, conditions]
              labelsFromPath:
                type: [type]
              valueFrom: [status]
        - name: next_round_time_seconds
          help: When the next round is due, or when the one that is running started
          each:
            type: Gauge
            gauge:
              path: [status, nextRoundTime]
          errorLogV: 5 # It is missing if there is no schedule
        - name: checks
          help: Checks of the last round by result
          each:
            type: Gauge
            gauge:
              path: [status, summary]
              labelFromKey: result
```

With the kube-prometheus-stack chart, put this under `kube-state-metrics.customResourceState.config`, set
`kube-state-metrics.customResourceState.enabled` to `true`, and allow kube-state-metrics to read the resource:

```yaml
kube-state-metrics:
  rbac:
    extraRules:
      - apiGroups: [netchecks.io]
        resources: [networkmatrices]
        verbs: [list, watch]
```

Then add the alerts:

```yaml
apiVersion: monitoring.coreos.com/v1
kind: PrometheusRule
metadata:
  name: network-matrix
spec:
  groups:
    - name: network-matrix
      rules:
        - alert: NetworkMatrixNotVerified
          expr: netchecks_matrix_condition{type="Verified"} != 1
          for: 5m
          annotations:
            summary: Network matrix {{ $labels.matrix }} isn't verified
        - alert: NetworkMatrixNotRunning
          expr: time() - netchecks_matrix_next_round_time_seconds > 3600
          annotations:
            summary: Network matrix {{ $labels.matrix }} should have been checked over an hour ago
```

`NetworkMatrixNotVerified` also fires while a changed matrix has no results yet, and for a matrix that doesn't declare
anything. Limit it with the `matrix` label if you have some that you only use as a survey. A matrix that is suspended,
or that has no schedule, isn't due and doesn't raise `NetworkMatrixNotRunning`.

## Who can create a NetworkMatrix

A `NetworkMatrix` is cluster-scoped, because it starts pods in several namespaces with the labels and service account
name of any workload there. Only give people permission to create one if they may start pods in every namespace.
