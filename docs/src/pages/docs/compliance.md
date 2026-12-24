---
title: Compliance Reporting
description: Automated compliance evidence for regulated Kubernetes environments.
---

Netchecks **Compliance Pro** turns the results of your network tests into reports for an audit. They show which controls your tests support, when the tests ran and what is missing.

---

## Supported Frameworks

| Framework | What the network tests can show |
|---|---|
| CIS Kubernetes Benchmark | The network plugin enforces NetworkPolicies (5.3.1), and every namespace has one (5.3.2) |
| PCI DSS v4.0.1 | Traffic out of the cardholder data environment is restricted, and segmentation works between assessments |
| SOC 2 | Boundaries between systems hold, and are tested on a schedule during the audit period |

See [compliance annotations](/docs/compliance-annotations) for the control IDs and what counts as evidence. A report
supports an assessment and doesn't replace one. For example, PCI DSS 11.4.5 asks for a penetration test, which these
tests complement.

---

## How It Works

Compliance Pro builds on the open source Netchecks operator. You define NetworkAssertions that map to compliance controls, and Netchecks runs them on a schedule. A PolicyReport holds only the latest results, so for evidence of a period, `netchecks-compliance collect` archives them while the period lasts.

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: pci-cde-isolation
  namespace: cardholder-data
  annotations:
    netchecks.io/controls: "pci-dss-v4/1.3.2, pci-dss-v4/11.4.5"
    netchecks.io/description: Verify CDE namespace cannot reach the public internet
spec:
  schedule: "*/15 * * * *"
  rules:
    - name: no-egress-to-internet
      type: tcp
      host: 1.1.1.1
      port: 443
      expected: fail
      validate:
        message: CDE should not have internet egress
```

---

## Getting Started with Compliance Pro

Compliance Pro includes exportable reports and priority support. The [examples](https://github.com/hardbyte/netchecks/tree/main/operator/examples/compliance) have assertions to start from.

[Get Compliance Pro](https://buy.stripe.com/7sY4gA8HQ3VMeOF3TuaMU03) to start generating automated compliance evidence for your Kubernetes clusters.

For questions, [contact us](https://calendly.com/brian-thorne-netchecks/30min) to discuss your compliance requirements.
