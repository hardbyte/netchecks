---
title: Getting started
pageTitle: Getting started with Netchecks
description: Install the Netchecks operator and run your first network assertion.
---

Install the operator, run one check, and read its result. {% .lead %}

---

## Install the operator

You need a Kubernetes cluster, `kubectl` configured to talk to it, and Helm 3.

```shell
helm repo add netchecks https://hardbyte.github.io/netchecks
helm upgrade --install netchecks netchecks/netchecks \
  -n netchecks --create-namespace
```

If the cluster already has `PolicyReport` resources from another tool such as Kyverno, read
[this note](/docs/installation#clusters-that-already-use-policy-report) first.

Wait for the operator to be ready:

```shell
kubectl wait deployment -n netchecks -l app.kubernetes.io/instance=netchecks \
  --for condition=Available --timeout=90s
```

## Write an assertion

This `NetworkAssertion` has one rule that should succeed and one that should not. Save it as
`first-assertion.yaml`:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: first-assertion
  namespace: default
spec:
  schedule: "*/5 * * * *"
  rules:
    - name: kubernetes-api-reachable
      type: tcp
      host: kubernetes.default.svc
      port: 443
      expected: pass
    - name: internet-blocked
      type: tcp
      host: 1.1.1.1
      port: 443
      expected: fail
```

```shell
kubectl apply -f first-assertion.yaml
```

Netchecks creates a `CronJob` in the same namespace. On each run it starts a probe pod that tries both
connections.

## Read the result

After the first run, up to five minutes later, there is a `PolicyReport` with the same name as the assertion:

```shell
kubectl get policyreport first-assertion -n default
```

On a cluster with no egress restrictions, expect one pass and one fail. The `internet-blocked` rule fails
because the connection to `1.1.1.1` succeeded. To see each rule:

```shell
kubectl get policyreport first-assertion -n default \
  -o jsonpath='{range .results[*]}{.rule}{"\t"}{.result}{"\n"}{end}'
```

Add a network policy that blocks egress to the internet, and the rule passes on the next run.

{% callout title="Test the pod you care about" %}
Network policies select pods by label. To test the policy on a real workload, give the probe pod
the labels your policies select on and the same service account. See
[Configuring probe pods](/docs/probe-pods).
{% /callout %}

{% unreleased %}
Don't copy `app.kubernetes.io/name`, `app.kubernetes.io/instance` or `app.kubernetes.io/component`: the operator
uses them to find its probes, and no report is written if they change.
{% /unreleased %}

## Clean up

```shell
kubectl delete networkassertion first-assertion -n default
```

{% quick-links %}

{% quick-link title="TCP checks" icon="installation" href="/docs/tcp" description="Test connections to databases, caches and other services." /%}

{% quick-link title="HTTP checks" icon="theming" href="/docs/http" description="Send requests and validate the response." /%}

{% quick-link title="Probe pods" icon="presets" href="/docs/probe-pods" description="Run probes with the labels and identity of a workload." /%}

{% quick-link title="Alerting" icon="plugins" href="/docs/alerting" description="Get told when a result changes." /%}

{% /quick-links %}
