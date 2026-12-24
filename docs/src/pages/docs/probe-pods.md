---
title: Configuring probe pods
description: Run probes with the same labels, identity and runtime as the workload they stand in for.
---

Each `NetworkAssertion` runs in its own pod, not inside your workload. A result only tells you about
your workload if the probe pod is treated the same way, so copy the settings that affect its network
access into `spec.template`.

---

## Supported fields

| Field | Use it to |
| --- | --- |
| `metadata.labels` | Match the network policies that select your workload |
| `metadata.annotations` | Match settings that other controllers read from annotations |
| `spec.serviceAccountName` | Run with your workload's identity |
| `spec.nodeSelector` | Run on the same nodes |
| `spec.tolerations` (unreleased) | Run on nodes with taints |
| `spec.affinity` (unreleased) | Run on nodes chosen by affinity rules |
| `spec.runtimeClassName` (unreleased) | Run under the same container runtime, such as gVisor or Kata Containers |

Other fields in the template are ignored. In particular, the author of a `NetworkAssertion` can't change
the security context, use the host's network or add containers.

## Which labels to copy

{% unreleased %}
There is no `netchecks.io/assertion` label. For a scheduled assertion, don't replace `app.kubernetes.io/name` or
`app.kubernetes.io/instance`, because the operator then doesn't find its results.
{% /unreleased %}

Copy every label that a network policy could select on. That often includes `app.kubernetes.io/name` and
`app.kubernetes.io/instance`, which Helm charts set on their pods. Netchecks sets those labels on probe pods
too, but the values in your template replace them. To find the probe pods of an assertion, use the
`netchecks.io/assertion` label, which can't be replaced:

```shell
kubectl get pods -l netchecks.io/assertion=<network-assertion>
```

### Services don't send traffic to probes

{% unreleased %}
Probe pods have no readiness gate, so Services can send them traffic while they run.
{% /unreleased %}

With your workload's labels, a probe pod is also selected by your workload's Services. Probe pods have a
[readiness gate](https://kubernetes.io/docs/concepts/workloads/pods/pod-lifecycle/#pod-readiness-gate),
`netchecks.io/accepts-traffic`, that is never satisfied. They are therefore never ready, and Services leave
them out of their endpoints. The exception is a Service with `publishNotReadyAddresses: true`.

### Other selectors

These also see a probe pod that has your workload's labels:

- **PodDisruptionBudget.** Kubernetes can't work out the expected number of pods if some of them belong to a
  Job, so a budget with `maxUnavailable` or a percentage can stop allowing evictions while the pod exists.
  A `minAvailable` with a whole number still works.
- **HorizontalPodAutoscaler.** Probe pods are counted when it averages metrics over the selected pods, which
  can make it scale more cautiously.
- **Pod anti-affinity.** If your workload must not share a node with pods that have its labels, a probe
  can't be scheduled on a node that already runs a replica, and a replica can't be scheduled next to a
  running probe.

If one of these is a problem, leave out a label that the selector needs but your network policies don't.

## Security context

{% unreleased %}
Probe pods run as root and are rejected in namespaces that enforce the `restricted` standard.
{% /unreleased %}

Probe pods meet the `restricted`
[Pod Security Standard](https://kubernetes.io/docs/concepts/security/pod-security-standards/). They run as
a non-root user with a read-only filesystem and no capabilities. To change this for all probes, set
`probeConfig.podSecurityContext` and `probeConfig.securityContext` in the Helm values.

Probes run as user 1000, so a Secret or ConfigMap that you mount with a `defaultMode` such as `0400` isn't
readable. Leave `defaultMode` out, or set `probeConfig.podSecurityContext.fsGroup`.

## Settings for all probes

{% unreleased %}
Only `probeConfig.resources` is applied.
{% /unreleased %}

The Helm chart also applies `probeConfig.podAnnotations`, `nodeSelector`, `tolerations`, `affinity`,
`imagePullSecrets` and `resources` to every probe pod. The template of a `NetworkAssertion` adds to the
annotations and replaces the other settings that it supports. Image pull secrets must exist in the
namespace of each `NetworkAssertion`.

## Names

{% unreleased %}
The operator overwrites or deletes an unrelated object that has the name of a `NetworkAssertion`. Use names that
nothing else in the namespace uses.
{% /unreleased %}

The operator creates a ConfigMap, a Job or CronJob, and a `PolicyReport` with the name of the
`NetworkAssertion`. If one of them already exists and belongs to something else, the operator changes
nothing and reports the reason `NameConflict` in the assertion's status. Names can have at most 63
characters, or 52 with a `schedule`.

## Testing a sandboxed workload

{% unreleased %}
`runtimeClassName` is ignored in the current release. The other fields work.
{% /unreleased %}

AI agents and other untrusted code often run under a sandboxed runtime, which can have its own network
stack. This example checks what a pod with an agent's labels, service account and runtime can reach:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: agent-sandbox-egress
  namespace: agents
spec:
  schedule: "*/10 * * * *"
  template:
    metadata:
      labels:
        app: agent-sandbox
    spec:
      serviceAccountName: agent-sandbox
      runtimeClassName: gvisor
  rules:
    - name: metadata-service-blocked
      type: tcp
      host: 169.254.169.254
      port: 80
      expected: fail
      validate:
        message: Agents must not reach the cloud metadata service.
```

The [RuntimeClass](https://kubernetes.io/docs/concepts/containers/runtime-class/) must already exist in
the cluster. If it doesn't, Kubernetes rejects the probe pod and no new result is written, so a
`PolicyReport` from an earlier run stays as it was. Check for `FailedCreate` events on the probe's Job.

If the sandbox nodes are tainted, add the toleration to the RuntimeClass under `scheduling.tolerations`.
Kubernetes applies it to every pod that uses the class.
