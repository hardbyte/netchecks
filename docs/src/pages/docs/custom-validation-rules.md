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
    - name: github-expected-ip
      type: dns
      server: 1.1.1.1
      host: github.com
      expected: pass
      validate:
        message: DNS requests to cloudflare's 1.1.1.1 should contain a specific IP address for github.com
        pattern: "data['A'].contains('20.248.137.48')"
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
- `outcome` - `reached`, `blocked` or `inconclusive`, see [below](#asserting-that-access-is-blocked)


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


## Asserting that access is blocked

Use `expected: fail` on an `http` or `tcp` rule to assert that a destination is blocked. The probe
records an `outcome`, which decides the result when the rule has no custom `validate.pattern`:

| Outcome | Meaning | Result |
| --- | --- | --- |
| `blocked` | The connection timed out, was refused, or was rejected by the network or an egress proxy | `pass` |
| `reached` | The destination answered, including with a 403 or an invalid certificate | `fail` |
| `inconclusive` | The hostname didn't resolve, the connection was dropped after being accepted, or the check is misconfigured | `error` |

If the namespace also blocks DNS, use an IP address so that the check tests the connection itself.

A service that is down looks the same as one that is blocked. Pair the rule with an
`expected: pass` rule for the same destination from somewhere that should have access.

If you add a `validate.pattern`, the rule passes when the pattern is false, whatever the response. An
inconclusive check is still an `error`. For example, if a gateway blocks requests by answering 403,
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

## Links

- [Introduction to CEL](https://github.com/google/cel-spec/blob/master/doc/intro.md)
- [CEL Specification](https://github.com/google/cel-spec/blob/master/doc/langdef.md)