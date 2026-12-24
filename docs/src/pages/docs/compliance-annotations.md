---
title: Compliance annotations
description: Annotate NetworkAssertions with compliance framework control IDs for audit-ready reporting.
---

# Compliance Annotations

Netchecks supports compliance annotations on `NetworkAssertion` resources. These annotations map
your active network tests to specific compliance framework controls, enabling automated generation
of audit-ready compliance reports via [netchecks-compliance](/docs/compliance).

## Supported Annotations

| Annotation | Description | Example |
|---|---|---|
| `netchecks.io/controls` | Comma-separated list of compliance control IDs | `"pci-dss-v4/1.3.2, soc2/CC6.6"` |
| `netchecks.io/description` | Human-readable description of what this assertion verifies | `"Verify CDE egress is restricted"` |
| `netchecks.io/severity` | Risk severity: `critical`, `high`, `medium`, `low` | `"critical"` |

## Supported Frameworks

| Framework | Control IDs | License |
|---|---|---|
| CIS Kubernetes Benchmark | `cis-k8s/5.3.1`, `cis-k8s/5.3.2` | Free |
| PCI DSS v4.0.1 | `pci-dss-v4/1.2.1`, `pci-dss-v4/1.3.2`, `pci-dss-v4/11.4.5`, `pci-dss-v4/11.4.6` | Pro |
| SOC 2 | `soc2/CC6.1`, `soc2/CC6.3`, `soc2/CC6.6`, `soc2/CC6.7`, `soc2/CC6.8`, `soc2/CC7.1`, `soc2/CC7.2`, `soc2/CC8.1` | Pro |

Earlier versions of this page used `11.3.4` and `11.3.4.1`, the PCI DSS v3.2.1 numbers for segmentation tests. They are
`11.4.5` and `11.4.6` (service providers) in v4. The old numbers still work, with a warning.

## Example

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: cde-isolation-egress
  namespace: payments
  annotations:
    netchecks.io/controls: "pci-dss-v4/1.3.2, pci-dss-v4/11.4.5"
    netchecks.io/description: >
      Verify CDE namespace cannot reach external networks except
      approved payment processor endpoints.
    netchecks.io/severity: critical
spec:
  schedule: "*/30 * * * *"
  rules:
    - name: block-egress-to-internet
      type: tcp
      host: 1.1.1.1
      port: 443
      expected: fail
      validate:
        message: CDE pods must not reach arbitrary external hosts
    - name: allow-payment-processor
      type: tcp
      host: api.stripe.com
      port: 443
      expected: pass
      validate:
        message: CDE pods must be able to reach payment processor
```

## How It Works

1. **Annotate** your `NetworkAssertion` resources with `netchecks.io/controls` to map tests to
   compliance framework controls.
2. The netchecks operator runs the tests as usual, producing `PolicyReport` resources.
3. The **netchecks-compliance** tool reads both the `NetworkAssertion` annotations and `PolicyReport`
   results, then maps them to framework controls.
4. It writes a PDF, HTML or JSON report with a status and the evidence for each control.

## Control Mapping Logic

| Status | Meaning |
|---|---|
| **PASS** | Every NetworkAssertion mapped to the control has a current, complete and passing PolicyReport, and the evidence is of the kind that the control needs |
| **FAIL** | A test contradicts the control |
| **NOT_ASSESSED** | Anything else, such as no mapped NetworkAssertion, a missing or outdated report, or a check that ended in `error` |

Most of the controls claim that traffic is restricted, so they need at least one `http` or `tcp` rule with
`expected: fail`. CIS 5.3.2 needs one in every namespace, as well as a NetworkPolicy. SOC 2 CC7.1 and CC7.2 need a
check with a `schedule`.

A status covers the network tests only. Most controls also ask for things that a network test can't show, such as
documentation, reviews or a penetration test, so a **PASS** is evidence for an assessor and not proof of compliance.

## Generating Reports

The `netchecks-compliance` CLI isn't published on PyPI yet.
[Contact us](https://calendly.com/brian-thorne-netchecks/30min) for access, including for the free CIS report.

```bash
# Free CIS report (no license required)
netchecks-compliance report \
  --framework cis-k8s \
  --format pdf \
  --output cis-report.pdf

# PCI-DSS report (requires Pro license)
netchecks-compliance report \
  --framework pci-dss-v4 \
  --namespace payments \
  --format pdf \
  --output pci-report.pdf \
  --license license.jwt \
  --organization "Acme Corp" \
  --environment "Production"
```
