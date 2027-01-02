---
title: Installation
description: Install Netchecks in a Kubernetes cluster.
---

Netchecks operator is installed via Helm or directly via Kubernetes manifests.

---

## Prerequisites

Netchecks should work on any Kubernetes cluster version `1.21` or later. Helm 3 is recommended for installation, although static manifests are also provided.


## Installation


### Helm

The helm chart is available on [Artifact Hub](https://artifacthub.io/packages/helm/netchecks/netchecks/). To install the operator

```shell
helm repo add netchecks https://hardbyte.github.io/netchecks
helm upgrade --install netchecks netchecks/netchecks -n netchecks --create-namespace
```


### Clusters that already use PolicyReport

`PolicyReport` is a shared resource type, and other tools such as Kyverno install its CRDs too. If one of them already
did, Helm refuses to take over those CRDs. Install Netchecks without them:

```shell
helm upgrade --install netchecks netchecks/netchecks -n netchecks --create-namespace --set crds.groups.wgpolicyk8s=false
```

The operator needs the `v1beta1` or `v1alpha2` version. Check which versions are there:

```shell
kubectl get crd policyreports.wgpolicyk8s.io -o jsonpath='{.spec.versions[*].name}'
```


### Upgrading

Read the [changelog](https://github.com/hardbyte/netchecks/blob/main/CHANGELOG.md) first. Upgrading from chart 0.3 or
earlier needs a one-time step, because `helm upgrade` otherwise fails with `invalid ownership metadata`.


### Static Manifests

{% callout type="warning" title="Development build" %}
This manifest runs the images built from the `main` branch, not a release. Use Helm for anything you depend on.
{% /callout %}

Install the CRDs and the operator without Helm:

```shell
kubectl create namespace netchecks
kubectl apply -f https://github.com/hardbyte/netchecks/raw/main/operator/manifests/deploy.yaml
```


## Software Supply Chain Integrity

Netchecks docker images are all built by GitHub actions, cryptographically signed using [SigStore cosign](https://github.com/sigstore/cosign)
and hosted on GitHub Container Registry (GHCR).
