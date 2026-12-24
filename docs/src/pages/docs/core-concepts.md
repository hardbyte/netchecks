---
title: Core concepts
description: How assertions, rules, probes and reports fit together in Netchecks.
---

Netchecks compares what the network does with what you said it should do. You write the expectation, a
probe tries it, and a report records whether they match.

---

## NetworkAssertion

A `NetworkAssertion` is a Kubernetes resource that holds a list of rules and an optional schedule. With a
`schedule`, Netchecks creates a `CronJob` for it. Without one, the rules run once in a `Job`.

## Rules

Each rule describes one check. Its `type` decides what the probe does: open a [TCP](/docs/tcp) connection,
send an [HTTP](/docs/http) request, look up a [DNS](/docs/dns) name, query [PostgreSQL](/docs/postgres), or
read [a ConfigMap or Secret](/docs/k8s_data).

`expected` says how the check should turn out:

- `expected: pass` is the default. The rule passes when the check succeeds.
- `expected: fail` reverses it. The rule passes when the check doesn't succeed, which is how you assert that
  something is blocked.

Every type has a default test for success, such as a DNS response of `NOERROR` with at least one `A` record.
Replace it with your own [validation rule](/docs/custom-validation-rules) when you need to.

## Probe pods

Rules run in a pod of their own, in the namespace of the assertion. The result describes what that pod can
do. To learn about a workload, [give the probe the labels your policies select on and the same service account](/docs/probe-pods).

## PolicyReport

The operator reads the probe's output and writes a `PolicyReport` with the same name and namespace as the
assertion. It has one result for each rule and a count of passes and failures. `PolicyReport` is a shared
format, so tools such as Kyverno's Policy Reporter can turn results into
[metrics and alerts](/docs/alerting).

## Pair blocked with allowed

A connection can fail because a policy blocked it or because nothing was listening. One rule can't tell you
which. Where it matters, add a second assertion that reaches the same destination from a pod that should have
access. If the first is blocked and the second connects, the service is up and the block is real.
