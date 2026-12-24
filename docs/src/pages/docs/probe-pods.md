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
| `spec.runtimeClassName` (unreleased) | Run under the same container runtime, such as gVisor or Kata Containers |

Other fields in the template are ignored.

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
