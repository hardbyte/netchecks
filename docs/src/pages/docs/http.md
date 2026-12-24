---
title: HTTP NetworkAssertions
description: HTTP NetworkAssertions allow you to test HTTP requests from your cluster.
---


This example shows how to write and run a `NetworkAssertion` that checks HTTP requests are
working within a namespace. This example should work on any Kubernetes cluster with Netchecks
installed.


## HTTP NetworkAssertion

We create a `NetworkAssertion` to verify that the kubernetes API is available and
responds to a GET request `https://kubernetes/version`. The `NetworkAssertion` has a 
custom label `optional-label: applied-to-test-pod` that will be applied to the test pod, 
and a `schedule` to run the test every 10 minutes. `verify-tls-cert` is set to `false`
to disable TLS certificate verification because most Kubernetes clusters use self-signed
certificates internally.


```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: http-k8s-api-should-work
  namespace: default
  annotations:
    description: Assert pod can connect to k8s API
spec:
  template:
    metadata:
      labels:
        optional-label: applied-to-test-pod
  schedule: "*/10 * * * *"
  rules:
    - name: kubernetes-version
      type: http
      url: https://kubernetes/version
      verify-tls-cert: false
      expected: pass
      validate:
        message: Http request to Kubernetes API should succeed.
```

## Headers and Response Validation

The following example shows how to pass a header, and shows how to validate a custom condition.
The validation pattern ensures that the body is valid JSON, containing a `headers` key. The
`headers` key should contain a `X-Netcheck-Header` header with the "secret" value:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: http-header-example
  namespace: default
  annotations:
    description: Assert header returned from pie.dev service
spec:
  schedule: "*/10 * * * *"
  rules:
    - name: pie-dev-headers-and-validation
      type: http
      url: https://pie.dev/headers
      headers:
        "X-Netcheck-Header": "secret"
      expected: pass
      validate:
        message: Http request with header to pie.dev service should reply with header value
        pattern: "parse_json(data.body).headers['X-Netcheck-Header'] == 'secret'"
```

The pattern has to evaluate to `true` or `false`. See
[rules without a true or false answer](/docs/custom-validation-rules#rules-without-a-true-or-false-answer).

## Asserting That a Request Is Blocked

With `expected: fail`, the rule passes only if no connection could be made. Any response is a `fail`, even a 403, and a
hostname that doesn't resolve is an `error`. A refused connection or a timeout counts as blocked, but a service that
isn't running causes them too, and the probe can't tell the difference. See
[asserting that access is blocked](/docs/custom-validation-rules#asserting-that-access-is-blocked).

## JSON Request Body

{% unreleased %}
The current release ignores `json` and sends an empty request.
{% /unreleased %}

Set `json` to send a JSON document with a `post`, `put` or `patch` request. Netchecks sends it with
`Content-Type: application/json`, unless the rule sets another JSON content type such as
`application/merge-patch+json`.

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: http-json-example
  namespace: default
spec:
  context:
    - name: api
      secret:
        name: api-credentials
    - name: settings
      inline:
        retries: 3
  rules:
    - name: create-item
      type: http
      method: post
      url: https://api.example.com/items
      json:
        token: "{{ api.TOKEN }}"
        retries: "{{ settings.retries }}"
        tags: ["synthetic"]
      expected: pass
      validate:
        message: The API should accept a new item.
```

A value that is exactly one [template](/docs/external-data) keeps its type, so `retries` is sent as the number `3`.
Values from Secrets and ConfigMaps are strings. Use `parse_json` to convert them, for example
`"{{ parse_json(api.LIMITS) }}"`. In a longer string such as `"item-{{ settings.retries }}"` the value is inserted as
text. The run fails with a configuration error if a template in the body
can't be evaluated.

The request body and the response headers and body are redacted from the report, because a response can repeat
what was sent. So are the details of an error that follows a response.
Validation patterns can still use `spec.json` and `data.body`. See [Redaction](/docs/external-data#redaction).
The body is also stored in the NetworkAssertion and its ConfigMap, so take sensitive values from a Secret.

{% callout title="Redirects" type="warning" %}
Netchecks follows redirects. After a `301`, `302` or `303` response to a `post`, the next request is usually a `get`
without the body, and the rule validates that final response. After a `307` or `308` the body is sent again, even
to a different host.
{% /callout %}

{% callout title="Null values" type="warning" %}
Client-side `kubectl apply` removes null fields from a resource, so they never reach the probe. Use
`kubectl create`, or take the value from a template such as `"{{ null }}"`.
{% /callout %}

## Policy Report

After the `NetworkAssertion` has been applied, a `CronJob` will be created in the `default` namespace to run the test every 10 minutes. The `CronJob` will create a `Pod` that runs the test and then a `PolicyReport` resource with the same name as the `NetworkAssertion` will be created in the same namespace. An example `PolicyReport` created by Netchecks is shown below:

```yaml
apiVersion: wgpolicyk8s.io/v1alpha2
kind: PolicyReport
metadata:
  annotations:
    category: Network
    created-by: netcheck
    netcheck-operator-version: 0.6.0
  labels:
    app.kubernetes.io/component: probe
    app.kubernetes.io/instance: http-should-work
    app.kubernetes.io/name: netcheck
    job-name: http-should-work-manual-w7e1x
    optional-label: applied-to-test-pod
    policy.kubernetes.io/engine: netcheck
  name: http-should-work
  namespace: default
results:
  - category: http
    message: Rule from kubernetes-version
    policy: kubernetes-version
    properties:
      data: >-
        {"startTimestamp": "2023-01-08T04:20:52.433681", "status-code": 200,
        "endTimestamp": "2023-01-08T04:20:52.441192"}
      spec: >-
        {"type": "http", "shouldFail": false, "timeout": null,
        "verify-tls-cert": false, "method": "get", "url":
        "https://kubernetes/version"}
    result: pass
    rule: kubernetes-version-rule-1
    source: netcheck
    timestamp:
      nanos: 0
      seconds: 1673151652
summary:
  pass: 1
```
