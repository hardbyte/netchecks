---
title: Configuring probe pods
description: Run probes with the same labels, identity and runtime as the workload they stand in for.
---

Each `NetworkAssertion` runs in its own pod, not inside your workload. A result only tells you about
your workload if the probe pod is treated the same way, so copy the settings that affect its network
access: name the workload in `spec.workloadRef`, or set them yourself in `spec.template`.

---

## Copying from a workload

{% unreleased %}
`workloadRef` is ignored. Set the fields yourself in `spec.template`.
{% /unreleased %}

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: storefront-egress
  namespace: storefront
spec:
  schedule: "*/10 * * * *"
  workloadRef:
    kind: Deployment
    name: storefront
  rules:
    - name: metadata-service-blocked
      type: tcp
      host: 169.254.169.254
      port: 80
      expected: fail
```

`workloadRef` names a `Deployment`, `StatefulSet` or `DaemonSet` in the same namespace. The operator copies
these settings from its pod template:

- labels and annotations
- `serviceAccountName`
- `nodeSelector`, `tolerations` and `affinity`, except `podAntiAffinity`
- `runtimeClassName`
- `dnsPolicy`, `dnsConfig` and `hostAliases`

They replace the [settings for all probes](#settings-for-all-probes), and anything in `spec.template` replaces
them. A scheduled assertion follows changes to the workload within about five minutes. A one-time assertion uses
the workload as it was when the assertion was created or last edited.

If the workload doesn't exist, no probe runs and the assertion's status has the reason `WorkloadNotFound`.
Workloads that use the host's network aren't supported, because a probe pod would be treated differently. Their
status reason is `UnsupportedWorkload`. In both cases, every rule in the `PolicyReport` of an earlier run becomes an
`error`.

The probe is still a separate pod. It doesn't show what happens inside your containers, such as an application's
proxy settings, or on nodes other than the one it runs on. Netchecks doesn't use an ephemeral container in the
workload's own pod because those can't be removed, so a scheduled check would add one to the pod on every run.

{% callout title="Injected sidecars" type="warning" %}
Copied annotations can make a service mesh add a sidecar to the probe pod. A probe's Job only completes if the mesh
uses native sidecar containers. If it stays `Progressing`, enable them in the mesh or override the annotation
in `spec.template`.
{% /callout %}

## Supported template fields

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

If you don't use `workloadRef`, copy every label that a network policy could select on. That often includes
`app.kubernetes.io/name` and `app.kubernetes.io/instance`, which Helm charts set on their pods. Netchecks sets
those labels on probe pods too, but the values from your workload or template replace them. To find the probe pods
of an assertion, use the `netchecks.io/assertion` label, which can't be replaced:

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

{% unreleased %}
Finished probe pods keep their labels, so the first two effects last until the probe's Job is deleted. The chart
doesn't set default requests either.
{% /unreleased %}

These also see a probe pod that has your workload's labels, for as long as the probe's Job is running:

- **PodDisruptionBudget.** Kubernetes can't work out the expected number of pods if some of them belong to a
  Job, so a budget with `maxUnavailable` or a percentage doesn't allow evictions, for example to drain a node.
  A `minAvailable` with a whole number still works.
- **HorizontalPodAutoscaler.** Probe pods are counted when it averages metrics over the selected pods, which
  can make it scale more cautiously. It stops scaling if one of the pods has no resource request for a metric
  that it uses, so keep the CPU and memory requests in `probeConfig.resources`.
- **Pod anti-affinity.** If your workload must not share a node with pods that have its labels, a probe
  can't be scheduled on a node that already runs a replica, and a replica can't be scheduled next to a
  running probe. Kubernetes applies the rule of the running replicas even though `workloadRef` doesn't
  copy it, so the probe stays pending if every eligible node has a replica.

Once the Job has completed or failed, the operator gives its pods the default labels of a probe again. A Job takes
at most `probeConfig.activeDeadlineSeconds`, including retries.

On clusters with the admission plugin `OwnerReferencesPermissionEnforcement`, such as OpenShift, a finished probe can
still keep a PodDisruptionBudget from allowing evictions until one of the workload's pods changes. Set the Helm value
`operator.rbac.deletePods` to `true` there. It allows the operator to delete pods, which the plugin requires for a
change to a pod's owner.

If you copy the labels of a DaemonSet in `spec.template`, its controller deletes the finished probe pod along with its
logs. The results are kept. This doesn't happen with `workloadRef`.

If the effect during a run is a problem too, use a different value for a label that the selector needs but your
network policies don't.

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

### Who can create a NetworkAssertion

Creating a `NetworkAssertion` is roughly equivalent to creating a pod in that namespace. Its author can use any
service account, Secret and ConfigMap of the namespace, and send their contents to a destination of their choice.
Only give this permission to people who may also create pods there.

The probe pod doesn't mount the token of its service account, since it doesn't use the Kubernetes API. Cloud
identities that are tied to a service account, such as IAM roles, still work.

## Settings for all probes

{% unreleased %}
Only `probeConfig.resources` is applied.
{% /unreleased %}

The Helm chart also applies `probeConfig.podAnnotations`, `nodeSelector`, `tolerations`, `affinity`,
`imagePullSecrets` and `resources` to every probe pod. The template of a `NetworkAssertion` adds to the
annotations and replaces the other settings that it supports. Image pull secrets must exist in the
namespace of each `NetworkAssertion`.

These settings control the timing of all probes:

| Helm value | Description | Default |
| --- | --- | --- |
| `probeConfig.startDelaySeconds` | How long a probe waits before its first check | `5` |
| `probeConfig.recheckDelaySeconds` | How long a probe waits, after its last check, before it checks blocked destinations again. `0` turns this off | `10` |
| `probeConfig.activeDeadlineSeconds` | How long a run can take, including retries | `900` |

Network plugins often start a pod a moment before they apply its network policies. A check in between can reach a
destination that is blocked for every other pod with the same labels. Increase the delay if results differ between
runs, for example on a busy cluster.

The reverse happens too: a pod can be isolated before the rules that allow its traffic are applied, and access that is
allowed then looks blocked. A probe therefore checks the destinations of `http` and `tcp` rules that passed because they
were blocked a second time, and reports the second result. `data.attempts` is `2` for those. A
[control](custom-validation-rules#proving-that-a-blocked-destination-is-up) doesn't detect this, because it runs in
another pod.

A run that reaches the deadline is stopped, for example because its pod can't be scheduled or its image can't be
pulled. Every rule is then reported as `error`. A scheduled run is skipped while the previous one is still running.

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
the cluster. If it doesn't, Kubernetes rejects the probe pod, and the rules become an `error` when the run reaches
its [deadline](#settings-for-all-probes). Check for `FailedCreate` events on the probe's Job.

If the sandbox nodes are tainted, add the toleration to the RuntimeClass under `scheduling.tolerations`.
Kubernetes applies it to every pod that uses the class.
