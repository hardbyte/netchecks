---
title: Custom Validation Rules
description: Writing custom validation rules.
---

Netchecks has built in default validation for each check type. For example, the `dns` check will pass if:
- the DNS response code is `NOERROR`, 
- there is at least one `A` record, and
- the resolver responds in under 10 seconds.

But you may want to instead define your own conditions for success. This is possible by
providing a `validate.pattern` in the rule configuration.

## Common Expression Language (CEL)

The validation pattern is defined using the _Common Expression Language_ (CEL) a simple expression language built on top of protocol buffer types by Google.

In Netchecks, the CEL expression is evaluated with the `data` returned by the check and `spec` objects in scope.

In addition to the [built-in functions](https://github.com/google/cel-spec/blob/master/doc/langdef.md#list-of-standard-definitions) 
(`endsWith`, `contains`, `timestamp` etc), Netchecks also provides the following:

- parse_json
- parse_yaml
- b64decode
- b64encode


## Examples

### HTTP Status and Body Validation

The following example checks that the GitHub status page returns a 200 or 201 status code and includes
the text "GitHub lives!" in the response body:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: github-should-live
  annotations:
    description: Check that GitHub reports itself as alive.
spec:
  rules:
    - name: github-status-should-work
      type: http
      url: https://github.com/status
      validate:
        message: Http request to github status API should succeed.
        pattern: "data.body.contains('GitHub lives!') && data['status-code'] in [200, 201]"
```

{% callout title="Identifiers" %}
Keys that are not valid identifiers in CEL (e.g. `status-code`) can be accessed with the `[]` operator.
{% /callout %}

### DNS Validation

DNS checks can also be validated with custom rules. The following example asserts that `A` record 
for `github.com` contains a particular IP address:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: dns-returns-specific-ip
spec:
  rules:
    - name: github-expected-ip
      type: dns
      server: 1.1.1.1
      host: github.com
      expected: pass
      validate:
        message: DNS requests to cloudflare's 1.1.1.1 should contain a specific IP address for github.com
        pattern: "'20.248.137.48' in data['A']"
```

## Writing Custom Rules

The easiest way to see the `data` and `spec` that can be used in a custom validation rule is by looking
at the `properties` of a PolicyReport's `results`:

```yaml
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
```

Note you can also get these with kubectl:

```shell
kubectl get policyreport/<network-assertion> -o jsonpath='{.results}'
```

## Data Available for Validation

### HTTP

The following keys are available in the `data` object for HTTP checks:
- `status-code` - the HTTP status code
- `body` - the HTTP response body
- `headers` - the HTTP response headers
- `outcome` (unreleased) - `reached`, `blocked` or `inconclusive`, see [below](#asserting-that-access-is-blocked)


{% callout title="Redaction" type="warning" %}
Note because `headers` often contain sensitive information they are not
included in the default output which can make debugging your assertions
more difficult! To include them set `disableRedaction` to `true` in the NetworkAssertion spec.
{% /callout %}
- 
### DNS 

- `response` - the raw DNS response
- `response-code` - the DNS response code e.g. `NOERROR`, `TIMEOUT`, `NXDOMAIN`, `DNSERROR`
- `A` - the `A` records returned by the DNS query
- `canonical_name` - the canonical name returned by the DNS query
- `expiration` - the expiration time of the DNS record


### Common

- `startTimestamp`
- `endTimestamp` 


{% callout title="Exceptions" type="warning" %}
If an exception occurs during the check, the `exception` and `exception-type` keys get set in the
data. 
{% /callout %}


## Rules without a true or false answer

{% unreleased %}
The current release judges other results by whether they are empty, and `expected: fail` passes when a pattern can't be
evaluated. It doesn't check rules before it runs them.
{% /unreleased %}

A pattern has to evaluate to `true` or `false`. Any other result, such as the text of `data.body`, is reported as an
`error`. Compare the value instead: `data.body == 'true'`.

A pattern can also fail to evaluate, for example because it reads a key that isn't in the data:

| Situation | `expected: pass` | `expected: fail` |
| --- | --- | --- |
| The destination answered | `fail` | `error` |
| The destination didn't answer, so `data['status-code']` and similar keys are missing | `fail` | depends on the [outcome](#asserting-that-access-is-blocked) |

The `message` of the result gives the reason. It names keys that are written in the pattern, but never quotes the data.

With `expected: fail`, check that a header or JSON body is there before you read it. This rule asserts that a server
doesn't identify itself, and `data.headers['X-Powered-By'] == 'PHP'` on its own would be an `error` without the header:

```yaml
      expected: fail
      validate:
        pattern: "'X-Powered-By' in data.headers && data.headers['X-Powered-By'] == 'PHP'"
```

In the same way, use `data['status-code'] == 200 && parse_json(data.body).debug == true` if only a 200 response has a
JSON body.

{% callout title="Known limitation" type="warning" %}
A `dns` or `postgres` rule with `expected: fail` still passes if the check failed for an unrelated reason, such as a
DNS server failure or a wrong database password. With `expected: pass`, a pattern such as `data.success == false` has the
same problem. Assert on `data['response-code']` or `data.sqlstate` with `expected: pass` instead.
{% /callout %}

`expected` must be `pass` or `fail`, and defaults to `pass`. The Kubernetes API server rejects a `NetworkAssertion` with
another value or an unknown `type`. In both the operator and the CLI, an invalid rule, including a pattern with a syntax
error, stops the run before any check is made.

## Asserting that access is blocked

{% unreleased %}
In the current release there is no `outcome`. A rule with `expected: fail` passes whenever the check doesn't
succeed, including when the hostname doesn't resolve or the server answers with an error.
{% /unreleased %}

Use `expected: fail` on an `http` or `tcp` rule to assert that a destination is blocked. The probe
records an `outcome`, which decides the result when the rule has no custom `validate.pattern`:

| Outcome | Meaning | Result |
| --- | --- | --- |
| `blocked` | The connection timed out, was refused, or was rejected by the network or an egress proxy | `pass` |
| `reached` | The destination answered, including with a 403 or an invalid certificate | `fail` |
| `inconclusive` | The hostname didn't resolve, the connection was dropped after being accepted, or the check is misconfigured | `error` |

If the namespace also blocks DNS, use an IP address so that the check tests the connection itself.

A service that is down looks the same as one that is blocked. Add a [control](#proving-that-a-blocked-destination-is-up)
to tell them apart.

`expected: fail` is the simplest way to assert that access is blocked. A pattern such as `data.connected == false` with
`expected: pass` is also true when the hostname doesn't resolve. If the check is inconclusive, an `http` or `tcp` rule
like that is an `error` too, unless the result of the pattern depends on `data.outcome`. Use `== 'blocked'` rather than
`!= 'reached'`, which is also true for an inconclusive check:

```yaml
        pattern: "data.outcome == 'blocked'"
```

If you add a `validate.pattern` to an `expected: fail` rule, it passes when the pattern is false, whatever the response. An
inconclusive check is still an `error`, and so is a pattern that
[can't be evaluated](#rules-without-a-true-or-false-answer) on the response. For example, if a gateway blocks requests by answering 403,
assert that response directly:

```yaml
    - name: gateway-denies-request
      type: http
      url: https://internal.example.com
      expected: pass
      validate:
        message: The gateway should deny this request.
        pattern: "data['status-code'] == 403"
```

## Asserting that a lookup, query or grant is refused

`dns`, `postgres` and `postgres-grants` rules record an `outcome` too, with meanings of their own:

| Check | Outcome | Meaning | Result |
| --- | --- | --- | --- |
| `dns` | `blocked` | the name did not resolve (`NXDOMAIN`), the server refused the query (`REFUSED`), or the query timed out | `pass` |
| `dns` | `reached` | the server answered `NOERROR` | `fail` |
| `dns` | `inconclusive` | any other resolver failure, such as `SERVFAIL` | `error` |
| `postgres` | `blocked` | the connection was refused, timed out, or could not be routed | `pass` |
| `postgres` | `reached` | the server rejected the statement because the role lacks the privilege (`SQLSTATE 42501`) | `pass` |
| `postgres` | `inconclusive` | the hostname did not resolve, the login or database was rejected, or the server answered with any other error, such as a syntax error or a statement timeout | `error` |
| `postgres-grants` | `inconclusive` | the check could not run, so it never looked at the privileges | `error` |

A DNS timeout counts as `blocked` for the same reason a TCP timeout does: a policy that drops
the query and a nameserver that is down look the same from the probe. Pair the rule with an
`expected: pass` lookup against the same server when the difference matters.

A `postgres` rule with `expected: fail` only passes on a denial. A statement that fails for
another reason, such as a typo'd table name or a write refused because `read-only` is on
(the default), is an `error`: it shows the destination was reached, but not that the role is
without the privilege the rule asserts it does not have.

## Proving that a blocked destination is up

{% unreleased %}
`control` is ignored. Compare the results of the two assertions yourself.
{% /unreleased %}

A `control` ties an `expected: fail` rule to a rule of another `NetworkAssertion` that checks the same
destination from somewhere that has access. The blocked result only counts if the control passed at about the
same time:

```yaml
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: storefront-egress
  namespace: shop
spec:
  schedule: "*/15 * * * *"
  workloadRef:
    kind: Deployment
    name: storefront
  rules:
    - name: database-blocked
      type: tcp
      host: db.shop.svc
      port: 5432
      expected: fail
      control:
        assertion: database-is-up
        rule: database
---
apiVersion: netchecks.io/v1
kind: NetworkAssertion
metadata:
  name: database-is-up
  namespace: shop
spec:
  schedule: "*/15 * * * *"
  workloadRef:
    kind: Deployment
    name: orders
  rules:
    - name: database
      type: tcp
      host: db.shop.svc
      port: 5432
      expected: pass
```

| Field | Description | Default |
| --- | --- | --- |
| `assertion` | Name of the other `NetworkAssertion` | (required) |
| `rule` | Name of its rule | (required) |
| `namespace` | Its namespace | The same namespace |
| `maxAgeSeconds` | How far apart the two results can be | `3600` |

A `pass` becomes an `error`, with a message that says why, unless the control:

- is a `tcp` or `http` rule without `expected: fail`, for the same host and port. A `tcp` rule and an `http` rule
  can control each other;
- passed, and reached the destination, within `maxAgeSeconds` before or after this result;
- ran with the current spec of its assertion.

A `fail` stays a `fail`. While a control isn't satisfied, the operator checks it again about every minute, so
it doesn't matter which assertion runs first. If the control fails later, but still within `maxAgeSeconds` of a
result that it backed up, that result becomes an `error` too. Only the latest result of a control is kept, so a failure
isn't noticed if the control has recovered before the operator checks it again.

### Scheduling a control

Give the control a schedule if the blocked rule has one, and make `maxAgeSeconds` longer than the control's interval.
A control without a schedule only runs once, so scheduled results become an `error` once it is older than
`maxAgeSeconds`.

Editing any part of the control's `spec` invalidates its results until it has run again. New blocked results are an
`error` in the meantime, which can take a full interval if the control is scheduled.

### Using the same destination

Hosts are compared as they are written, so use the same one in both rules. It must also mean the same thing in both
probe pods:

- If the control is in another namespace, use an IP address or a full name, such as `db.shop.svc` or
  `db.shop.svc.cluster.local`. Short names such as `db` or `db-0.db` are looked up in the pod's own namespace first.
  End an external name that has only one dot with another one, as in `example.com.`
- A name can't be used if it's in the `hostAliases` of either pod, or if the pods have a different `dnsPolicy` or
  `dnsConfig`. These are copied from the workload in `workloadRef`. Use an IP address instead.
- Loopback addresses are never accepted.

{% callout title="Service meshes" type="warning" %}
A sidecar can accept a TCP connection itself before it connects to the destination. A `tcp` control then passes even if
the destination is down. Use an `http` rule for the control if the destination speaks HTTP, and check the response with
a [validation pattern](#writing-custom-rules) that the mesh's own error page doesn't match.
{% /callout %}

The `control` property of the result in the `PolicyReport` records which control was used, its result and when
it ran.

### Controls in another namespace

A control reveals whether a check in its namespace passed. An assertion therefore has to list the namespaces that
may refer to it, or `*` for all of them:

```yaml
metadata:
  name: database-is-up
  namespace: data
  annotations:
    netchecks.io/allow-control-from: "shop, checkout"
```

This is unrelated to the [compliance controls](compliance-annotations) in the `netchecks.io/controls` annotation.

## Links

- [Introduction to CEL](https://github.com/google/cel-spec/blob/master/doc/intro.md)
- [CEL Specification](https://github.com/google/cel-spec/blob/master/doc/langdef.md)