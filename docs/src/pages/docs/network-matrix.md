---
title: Network matrix
description: Find out which workloads can reach which destinations.
---

A `NetworkMatrix` lists workloads and destinations. Netchecks tries to reach every destination as every workload,
and reports which ones it reached.

{% unreleased %}
There is no `NetworkMatrix` resource.
{% /unreleased %}

---

## Survey your cluster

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
kubectl get clusterpolicyreport shop -o json \
  | jq -r '.results[] | [.policy, .rule, .result, .message] | @tsv'
```

Each result has the destination as its `policy` and the source as its `rule`:

| Result | Meaning |
| --- | --- |
| `warn` | The source reached the destination. Nothing declares whether it should |
| `skip` | The source didn't reach the destination, or the check was inconclusive, for example because the name doesn't resolve. `properties.outcome` is `blocked` or `inconclusive` |
| `error` | There is no result for this source. The message says why |

A survey never reports `fail`. A `skip` isn't proof that a network policy blocks the source: the destination could also
be down.

## Spec

| Field | Description | Default |
| --- | --- | --- |
| `schedule` | When to run further rounds, in cron format and UTC | Only after a change |
| `suspend` | Don't start new rounds | `false` |
| `sources[].name` | Name of the source in the results | Required |
| `sources[].namespace` | Namespace of the workload | Required |
| `sources[].workloadRef` | The `kind` (`Deployment`, `StatefulSet` or `DaemonSet`) and `name` of the workload | Required |
| `destinations[].name` | Name of the destination in the results | Required |
| `destinations[].tcp` | The `host` and `port` to open a connection to | `tcp` or `http` is required |
| `destinations[].http` | The `url` to send a GET request to. Any response counts as reached, including errors | `tcp` or `http` is required |
| `destinations[].timeoutSeconds` | How long to wait for the destination, from 1 to 60 | `5` |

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
the rules that allow a new pod's traffic. All the results are published together when every source has finished.

The Jobs of the last round are kept so that you can read the logs of their pods:

```shell
kubectl get jobs -A -l netchecks.io/matrix=shop
```

If a round takes longer than the interval of the schedule, the next one starts at the first scheduled time after it
has finished.

A source has no results if its workload doesn't exist, uses the host's network, or if the probe can't run in its
namespace, for example because of a resource quota. The other sources still get theirs. This is only tried again in
the next round, so a matrix without a schedule keeps the `error` until you change its sources or destinations.

## Conditions

| Condition | Status |
| --- | --- |
| `Ready` | `True` if the last round has results for every source. `False` if some have none, the schedule is invalid or the report can't be written. `Unknown` before the first round of a new or changed matrix has finished |
| `UndeclaredAccess` | `True` if a source reached a destination and nothing declares whether it should. `Unknown` if none did, but some sources have no results |

`status.summary` has the number of results of each kind in the last round.

## Who can create a NetworkMatrix

A `NetworkMatrix` is cluster-scoped, because it starts pods in several namespaces with the labels and service account
name of any workload there. Only give people permission to create one if they may start pods in every namespace.
