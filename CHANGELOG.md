# Changelog

## [Unreleased]

### Added

- **`AgentCheck`** ([#381](https://github.com/hardbyte/netchecks/issues/381)) runs an AI agent in the place of a workload, and lets it look for a way to a server that the workload must not reach. Only what arrives at that server decides the result, not what the agent says. The default agent is OpenCode, and any harness that speaks the Agent Client Protocol can take its place. See the [documentation](https://netchecks.io/docs/agent-check).
- `netcheck canary` runs a server that records which secret tokens reach it.
- There is a new image, `ghcr.io/hardbyte/netchecks-agent`, with the default agent and its tools. It is only used by an `AgentCheck`.

### Upgrade notes

- The chart adds the AgentCheck CRD, permissions for it, and a network policy for the canary in the operator's namespace. Upgrade the chart, the operator image and the probe image together.

## 0.11.0

### Security

- **Values that a rule takes from a Secret are now redacted** ([GHSA-3q24-6hm9-pg8m](https://github.com/hardbyte/netchecks/security/advisories/GHSA-3q24-6hm9-pg8m)) wherever a check repeats them: in URLs, queries, validation patterns, rule names, errors, and responses that echo the request. So are the password in a URL and credentials in request headers. The host and port of a destination stay visible. Results from before the upgrade can still contain such values until the next run, and so can the logs of old probe pods.
- A destination could keep an earlier `pass` in the PolicyReport by sending a response that was too large to store. Long details are now left out, and if Kubernetes refuses a report anyway, its results become `error`.
- One `NetworkAssertion` with a field of the wrong type, in any namespace, could stop the operator from reconciling all of them. The operator also logged the contents of every `NetworkAssertion` when that happened.

### Upgrade notes

- **Helm needs a one-time step to adopt the CRDs.** CRDs installed by chart ≤ 0.3.x carry no Helm ownership metadata, so `helm upgrade` to chart 0.6.0 fails with `invalid ownership metadata` until they are adopted once:

  ```bash
  for crd in networkassertions.netchecks.io policyreports.wgpolicyk8s.io clusterpolicyreports.wgpolicyk8s.io; do
    kubectl label crd "$crd" app.kubernetes.io/managed-by=Helm --overwrite
    kubectl annotate crd "$crd" meta.helm.sh/release-name=<release> meta.helm.sh/release-namespace=<namespace> --overwrite
  done
  ```

  Alternatively set `crds.install=false` and manage the CRDs outside the chart. Full details in the [chart README](operator/charts/netchecks/README.md).
- **`expected: fail` on `http` and `tcp` rules can report different results.** These rules used to pass whenever the check did not succeed, so a mistyped hostname or a 403 from a reachable server looked the same as a blocked connection. Without a custom validation rule they now report:
  - `pass` only if a connection was attempted and prevented;
  - `fail` if the destination was reached, including when it answers with an error status or an invalid certificate;
  - `error` if the check was inconclusive, for example because the hostname did not resolve.
- **`expected: fail` on `dns`, `postgres` and `postgres-grants` rules can report different results** ([#360](https://github.com/hardbyte/netchecks/issues/360)). They used to pass whenever the check did not succeed:
  - `dns` passes if the lookup timed out, was refused, or the name does not exist. Other failures, such as `SERVFAIL` or a name without an `A` record, are now `error`. An answer that took more than 10 seconds is now `fail`.
  - `postgres` passes if no connection could be made, or if the role lacks a privilege that the query needs (`SQLSTATE` 42501). Everything else is now `error`, including a hostname that does not resolve, a rejected login, a missing database, a mistyped table name, a statement timeout, and a write that `read-only` prevented. That last one hid roles that do have the privilege. Use `postgres-grants` to assert that a role can't connect to a database.
  - `postgres-grants` is now `error` if the privileges couldn't be checked.
- Rules with a custom `validate.pattern` keep their results, except that inconclusive checks are now `error` instead of `pass`. To keep asserting on a response such as a 404, add a pattern: `data['status-code'] in [200, 201]` reproduces the old behavior.
- If you alert on failed PolicyReport results, alert on `error` as well.
- Namespaces that block DNS should use an IP address in `expected: fail` rules. The compliance examples now do.
- **Probe pods no longer run as root.** They run as user 1000 with a read-only filesystem and no capabilities, which the `restricted` Pod Security Standard requires. This can affect you if:
  - you pin `probeConfig.image.tag` to 0.10.0 or earlier, whose image runs as root. Upgrade the image, or set `probeConfig.podSecurityContext.runAsUser: 1000`;
  - you mount a Secret or ConfigMap with a restrictive `defaultMode` such as `0400`. Leave it out, or set `probeConfig.podSecurityContext.fsGroup`.
- **Probes wait 5 seconds before their first check**, so results arrive a little later. See `probeConfig.startDelaySeconds` below. A probe image from 0.10.0 or earlier ignores the setting.
- **A probe run is stopped after 15 minutes.** If you have assertions that take longer, for example because many destinations time out, raise `probeConfig.activeDeadlineSeconds`.
- **Edited scheduled assertions are `Progressing` after the upgrade until their next run.** The Jobs of earlier versions don't record which spec they ran.
- The chart's ClusterRole no longer includes permissions that the operator stopped using. Upgrade the chart and the operator image together.
- **`probeConfig` settings that were ignored now apply**: `imagePullSecrets`, `podAnnotations`, `nodeSelector`, `tolerations` and `affinity`. Check your Helm values for leftovers.
- **A `NetworkAssertion` that shares its name with an unrelated ConfigMap, Job, CronJob or PolicyReport now reports `NameConflict`** and doesn't run. Earlier versions overwrote or deleted that object. Rename the assertion.
- **HTTP rules that set `body` are now rejected.** The field was silently ignored, so the check sent an empty request and could still pass. Use `json` instead. A `json` field was ignored too, and is now sent.
- **A validation pattern that can't be evaluated no longer satisfies `expected: fail` if the destination answered.** A misspelled key such as `data['status_code']` used to pass, and is now `error`. A key that is missing because there was no answer still counts as a false pattern. `internal` rules have no destination that could be blocked, so a missing context key is always an `error`.
  - Rules that relied on a missing header or on a body that isn't JSON have to check for it first: `'X-Powered-By' in data.headers && data.headers['X-Powered-By'] == 'PHP'`.
  - The same applies to `data['status-code']` after a failed certificate check or a redirect to an unreachable host. Assert on those with `expected: pass` and `data['exception-type'] == 'SSLError'`, for example.
- **A validation pattern must evaluate to `true` or `false`.** Other results are now `error`, for both values of `expected`. They used to be judged by whether they were empty, so `data.body` passed for any text, including `false`. Compare the value instead, for example `size(data.A) > 0` rather than `size(data.A)`.
- **`expected` must be `pass` or `fail`, and `type` must be a supported check.** A value such as `Fail` was silently treated as `pass`. An invalid rule now stops the run before any check is made, including rules in other assertions of the same configuration. That includes a pattern with a syntax error, a missing `host`, `url`, `dsn` or `query`, and an invalid `port`, which used to end the run halfway without any results.
- **`expected: pass` on an `http` or `tcp` rule is now `error` if the check was inconclusive**, even though the pattern is true. `data.connected == false` used to pass for a hostname that doesn't resolve. If the pattern should decide, make its result depend on `data.outcome`, for example `data.outcome == 'blocked'`. This also affects patterns that match a DNS error or a read timeout in `data.error`, `data.exception` or `data['exception-type']`: add `&& data.outcome == 'inconclusive'` to those.
- **The NetworkAssertion CRD now validates `spec.rules`.** At least one rule is required, each with a `name` and a supported `type`, and `expected` must be `pass`, `fail` or a template. Existing objects that break these rules stay in the cluster and still get status updates, but have to be corrected before they can be changed. Find them before upgrading, since GitOps tools will fail to sync them.
- **Probe pods no longer mount the token of their service account**, which they never used. Cloud identities tied to the service account still work.
- **The operator pod drops all capabilities and uses the `RuntimeDefault` seccomp profile.** To change that, set `operator.securityContext` and `operator.podSecurityContext`.
- **HTTP response bodies over 1 MiB are no longer in results.** `data['body-omitted']` is set instead of `data.body`, so a pattern that reads the body of such a response is `error`.
- **A malformed `NetworkAssertion` no longer stops the others from being reconciled.** It gets the reason `InvalidSpec`, and the CRD now also validates `schedule`, `context` and `disableRedaction`.

### CLI

- `netcheck run --exit-code` exits with code 3 if any rule has the status `fail` or `error`, or if there were no rules to run, for use in CI. Without it, the exit code is still 0 once all checks have run.
- `netcheck run --start-delay SECONDS`, or `NETCHECK_START_DELAY`, waits before the first check.
- `netcheck matrix` works with a `NetworkMatrix`. It reads JSON from `kubectl` and doesn't access the cluster.
  - `netcheck matrix new` creates one from the workloads and Services in a cluster.
  - `netcheck matrix show` prints the results as a grid.
  - `netcheck matrix baseline` adds the access that was found to its `allowFrom` lists, and prints the manifest for review.
- `netcheck run --recheck-delay SECONDS`, or `NETCHECK_RECHECK_DELAY`, checks blocked `http` and `tcp` destinations again after the last check, and reports the second result.
- Results explain in `message` why a validation pattern could not be evaluated. The message never quotes the data, which can contain secrets.
- **Security:** an invalid request header, such as one from a Secret that ends with a newline, no longer appears in `data.exception`. The error quoted the header's value, so earlier versions wrote it to the probe pod's log and the PolicyReport. Messages now give the type of an exception rather than its text, and a pattern with a syntax error is no longer quoted.
- The documented DNS pattern `data['A'].contains('192.0.2.1')` never worked, because `contains` only applies to strings. The examples now use `'192.0.2.1' in data['A']`.
- **JSON request bodies** for HTTP checks ([#352](https://github.com/hardbyte/netchecks/issues/352)): set `json` on an HTTP rule in the CLI configuration or a `NetworkAssertion`, or pass `--json` to `netcheck http`. Templates in the body keep their types, so numbers, booleans, nulls, objects and arrays are sent as such.
- The request body, and the response headers, body and error details of a request that has one, are redacted from results unless redaction is disabled. Responses to requests without a body are reported as before.
- `http`, `tcp`, `dns`, `postgres` and `postgres-grants` results include `data.outcome`: `reached`, `blocked` or `inconclusive`.
- Results of `expected: fail` rules explain a `fail` or `error` in `message`, which the operator copies into the PolicyReport.
- A validation pattern or template whose `parse_json`, `parse_yaml` or `b64decode` call fails no longer writes a warning to stderr. The warning could quote the input, and it mixed with the JSON results in the probe pod's log.
- `--should-fail -v` no longer prints that a check worked when it failed as expected, and the reverse.
- **Dependency refresh** via `uv lock --upgrade`: `common-expression-language` 0.5.6 → 0.8.0, typer 0.25 → 0.27, psycopg 3.3.5, pydantic 2.13.5, requests 2.34.2. The CEL wrapper now handles cel 0.8's `KeyError`/`TypeError` for missing fields and type mismatches, so rules such as `data['status-code'] == 200` still evaluate to `false` (rather than crashing) when a probe never received a response.

### Operator

- **`NetworkMatrix`** (`netchecks.io/v1alpha1`) shows which workloads can reach which destinations. List workloads and destinations, and the operator checks every combination and writes the results to a `ClusterPolicyReport`. Declare which access is right with `allowFrom` and `denyFrom`, then set `unlistedSources: Deny` to require that everything else is blocked. A blocked connection only passes if another workload shows that the destination is up ([#368](https://github.com/hardbyte/netchecks/issues/368)). See [Network matrix](https://netchecks.io/docs/network-matrix). Set the annotation `netchecks.io/run-requested-at` to run a round right away, and alert on `status.nextRoundTime` to notice when rounds have stopped.
- **Metrics for the latest result and freshness of each check** ([#355](https://github.com/hardbyte/netchecks/issues/355)). `netchecks_check_status`, `netchecks_check_last_run_timestamp_seconds`, `netchecks_check_last_success_timestamp_seconds` and `netchecks_check_last_duration_seconds` tell a failing check from one that stopped running. They cover scheduled assertions, are exported over OTLP like the existing metrics, and are read from the new `status.checks` field, so they survive operator restarts. See [Check metrics](https://netchecks.io/docs/check-metrics).
- `netchecks_probe_duration_seconds` counts each run once. It used to count the latest run again on every reconcile, so its sample count drops after the upgrade. The example Grafana alert for slow probes relied on the repeated samples. Import it again: it now uses `netchecks_check_last_duration_seconds`.
- **`spec.workloadRef`** runs a probe with the labels, annotations, service account, scheduling, runtime class and DNS settings of a live Deployment, StatefulSet or DaemonSet, instead of a copy in `spec.template` that has to be kept up to date. See [Configuring probe pods](https://netchecks.io/docs/probe-pods).
- **`control` on `expected: fail` rules** ties the result to a rule of another `NetworkAssertion` that reaches the same destination. A blocked result is reported as `error` instead of `pass` unless the control shows that the destination is up. Controls in another namespace have to allow it with the `netchecks.io/allow-control-from` annotation.
- **A crashed probe no longer leaves an old `pass` in place.** The operator only looked at probe pods that succeeded, so when a later run crashed, the PolicyReport and status kept the previous result. Once the probe Job has used up its retries, every rule is now reported as `error` with the exit code and the pod to check for logs. If you alert on failed PolicyReport results, alert on `error` as well.
- A `NetworkAssertion` whose probe crashed now has the status reason `ProbeFailed` instead of staying `Progressing`. While the Job is being retried, the status message describes the last failure ([#42](https://github.com/hardbyte/netchecks/issues/42)).
- `status.summary` no longer keeps counts from earlier runs, such as `{"pass": 1, "fail": 1}` for a single rule that went from passing to failing.
- **Probes no longer race the network plugin.** Many plugins start a pod before they have applied its network policies, so a check could reach a destination that is blocked. Probes now wait before their first check.
- **A blocked result needs two attempts.** Plugins can also be slow to apply the rules that allow a new pod's traffic, so access that is allowed could look blocked and an `expected: fail` rule could pass. Probes now check blocked `http` and `tcp` destinations again at the end of a run ([#368](https://github.com/hardbyte/netchecks/issues/368)).
- **A scheduled probe that can't start no longer keeps an old `pass`.** Its pod stayed pending, and a new one was added on every run. A run is now stopped at a deadline and reported as `error`, and runs of the same assertion don't overlap.
- Results are no longer presented as current if the assertion can't run, for example because of an invalid spec, a name conflict or a missing workload. The PolicyReport then has an `error` for every rule, and `status.summary` is removed.
- An edit whose Job or CronJob Kubernetes rejects, for example because of an invalid `schedule`, an admission policy or a quota, no longer leaves an old `pass` in the PolicyReport. Its rules are an `error`, and the status reason is `ProbeRejected`.
- A probe that doesn't report exactly one result per rule is an `error`.
- The labels of a workload are removed from a probe pod when its Job has finished. They would otherwise stop PodDisruptionBudgets from allowing evictions, and HorizontalPodAutoscalers from scaling, for as long as the Job existed.
- The results of a run are kept if its pod is deleted before its Job, for example along with its node. The status used to go back to `Progressing`.
- An unfinished Job from an earlier version gets a deadline after the upgrade, so that it can't prevent later runs.
- The operator resumes within seconds after an API server restart. It could take more than a minute before.
- `lastTransitionTime` only changes when the condition does.
- The finished Job of a scheduled assertion is noticed right away, also if it was created by hand.
- **The operator no longer changes objects it doesn't own.** A `NetworkAssertion` used to delete an unrelated Job or CronJob with the same name, and overwrite a ConfigMap, CronJob or PolicyReport. A conflict is now reported with the status reason `NameConflict`, before anything is created.
- Only Jobs created for an assertion are used as its results. Any Job with matching labels was accepted before, including one left over from a deleted assertion with the same name.
- **Results are tied to the spec that produced them.** After a scheduled assertion was edited, the result of its previous spec was still published as current. The status is now `Progressing` until the new spec has run, and the PolicyReport has a `netchecks.io/spec-generation` annotation with the generation it was made from.
- Probe pods meet the `restricted` Pod Security Standard, so probes can run in namespaces that enforce it. The new Helm values `probeConfig.podSecurityContext` and `probeConfig.securityContext` change this.
- Services never send traffic to probe pods. A probe with a workload's labels used to become a ready endpoint of that workload's Services while it ran.
- `spec.template.spec.tolerations` and `affinity` are applied to probe pods.
- Probe pods have a `netchecks.io/assertion` label, which the template can't override. The results of a scheduled assertion are now found even if its template sets `app.kubernetes.io/name` or `app.kubernetes.io/instance`.
- Deleting a one-time Job after a spec change also deletes its pods. They were left behind, and creating the new Job could fail and be retried.
- A name that is too long for a Job or CronJob is reported as `InvalidSpec`.
- `spec.template.spec.runtimeClassName` is applied to probe pods, so probes can run under the same runtime as the workload they stand in for, such as gVisor or Kata Containers. It was ignored before.
- **PolicyReport API version is discovered at runtime** instead of being hardcoded to `wgpolicyk8s.io/v1beta1` ([#347](https://github.com/hardbyte/netchecks/issues/347)). The operator uses `v1beta1` when served and falls back to `v1alpha2`, so it now works when another component's copy of the CRDs (e.g. Kyverno's, which serves only `v1alpha2`) owns the API group. `v1alpha1` is not selected because its result schema differs.
- A missing `wgpolicyk8s.io` API group (or one serving only unsupported versions) is now reported as a `PolicyReportApiUnavailable` status condition on the NetworkAssertion with an actionable message, and logged at startup, instead of an opaque `404 page not found`.
- **kube-rs 3.1 → 4.2, k8s-openapi 0.27 → 0.28**, plus a full `cargo update`.

### Helm Chart

- **CRD installation is configurable** ([#346](https://github.com/hardbyte/netchecks/pull/346), thanks @christianhuth). The CRDs moved from the chart's `crds/` directory (which Helm never templates) into `templates/`, gated by new values:
  - `crds.install` (default `true`; the long-documented `installCRDs` is honored as an alias and finally does something),
  - `crds.keep` (default `true`, annotates the CRDs with `helm.sh/resource-policy: keep` so `helm uninstall` leaves them and their `NetworkAssertion`/`PolicyReport` objects in place, as before),
  - `crds.groups.netchecks` / `crds.groups.wgpolicyk8s` to skip either API group, e.g. when Kyverno, Trivy or Kubescape already own the shared `wgpolicyk8s.io` CRDs.
- Removed a duplicate `policyreports.wgpolicyk8s.io` definition that was shipped inside `clusterpolicyreports.yaml`.
- Maintainer entry changed to the GitHub username `hardbyte` (required by chart-testing's maintainer validation).
- `probeConfig.imagePullSecrets`, `podAnnotations`, `nodeSelector`, `tolerations` and `affinity` are passed to the operator. They had no effect before.
- New values `probeConfig.startDelaySeconds` (5), `probeConfig.recheckDelaySeconds` (10) and `probeConfig.activeDeadlineSeconds` (900).
- New value `operator.rbac.deletePods` (off by default) for clusters with the `OwnerReferencesPermissionEnforcement` admission plugin, such as OpenShift. Turn it on if you use `spec.workloadRef` with workloads that have a PodDisruptionBudget.
- `probeConfig.resources` has small default requests. A HorizontalPodAutoscaler stops working if a pod that it selects has none.
- The CRD of `NetworkMatrix`, and permissions for it and for `ClusterPolicyReport`. If you install the CRDs yourself, add `networkmatrices.netchecks.io`. The operator works without it.
- The operator's ClusterRole can `get` and `list` Deployments, StatefulSets and DaemonSets, and `patch` pods, for `spec.workloadRef` and `NetworkMatrix`. It no longer has permissions that weren't used, such as deleting ConfigMaps, changing NetworkAssertions and creating events.
- Chart version **0.6.0**, `appVersion` 0.11.0.

### Static manifests

- `operator/manifests/deploy.yaml` is regenerated from the current chart and, for the first time, actually contains the CRDs — `helm template` never rendered the old `crds/` directory, so `kubectl apply -f .../deploy.yaml` previously installed an operator with no `NetworkAssertion` CRD despite what the docs said.

### Internal / CI

- Fork pull requests can pass CI: image pushes to `ghcr.io` are skipped for forks (and dependabot), which build the images locally and hand them to the integration-test job as artifacts — full test coverage, no registry access for forks.
- Chart linting (`ct lint`) now runs — it had been pointed at a non-existent directory. `ruff` is pinned in the lint workflow to the locked version (0.16.5) so rule additions no longer break CI on unrelated pushes; ruff 0.16 findings across the codebase fixed.
- Integration tests install the chart with `crds.keep=false` and uninstall with `--wait`, so repeated installs into fresh namespaces don't trip over left-over CRD ownership metadata.

## 0.10.0

### CLI

- **PostgreSQL probes** ([732d300](https://github.com/hardbyte/netchecks/commit/732d300)): two new check types, available from the CLI (`netcheck postgres`) and in NetworkAssertion rules.
  - `postgres` runs a single SQL statement and exposes `success`, `row-count`, `columns`, `rows` (and `sqlstate` on error) to CEL validation. Read-only transactions with rollback by default; `params`, `timeout`, `read-only`, `rollback` and `row-limit` are configurable.
  - `postgres-grants` validates *effective* privileges with PostgreSQL's `has_*_privilege` functions (so role membership and `PUBLIC` grants are accounted for). Rules select roles (by name, login flag, membership) and objects (databases, schemas, tables/views/materialized views/foreign tables, sequences, functions) and assert privileges are present (`mode: require`) or absent (`mode: deny`).
- `dsn`, `params`, `password` and `connection` fields are redacted from probe output by default.
- New [PostgreSQL docs](docs/src/pages/docs/postgres.md) including least-privilege guidance for the probe role (why a superuser or `pg_execute_server_program` member must not be used).

### Helm Chart

- Chart version 0.3.1, `appVersion` 0.10.0.

## 0.9.0

### Operator

- **PolicyReports now written as `wgpolicyk8s.io/v1beta1`** — the chart's PolicyReport CRD already has v1beta1 as the storage version; the operator now writes that directly instead of relying on Kubernetes to convert from v1alpha2 on the way to etcd. The v1alpha2 endpoint is still served for backward compatibility.

### Helm Chart

- **Chart version bumped to 0.3.0**, `appVersion` to 0.9.0.
- **`policy-reporter` subchart bumped 2.22.4 → 3.7.4** (major). Users with custom subchart values under `policy-reporter:` should review the upstream changelog. The subchart is opt-in (`policy-reporter.enabled=false` by default) and the keys netchecks itself sets (`enabled`, `ui.enabled`) are unchanged.

### Observability

- **Grafana dashboard** at [`docs/grafana/netchecks-dashboard.json`](docs/grafana/netchecks-dashboard.json) — 11 panels covering reconcile throughput / errors / duration, in-flight reconciliations, assertion processing, PolicyReport upserts, probe duration by type, and stat panel headlines.
- **Grafana unified-alerting rules** at [`docs/grafana/alerts/netchecks-alerts.yaml`](docs/grafana/alerts/netchecks-alerts.yaml) — five rules: operator down, reconcile error rate, reconcile p95, probe p95, no-successful-reconciles.
- **OTel Collector example** at [`operator/examples/observability/`](operator/examples/observability/) — minimal collector + ServiceMonitor wiring for kube-prometheus-stack.

### Documentation

- **Compliance annotations guide** at [`docs/src/pages/docs/compliance-annotations.md`](docs/src/pages/docs/compliance-annotations.md) with three example `NetworkAssertions` (PCI-DSS v4.0 CDE isolation, SOC 2 boundary protection, CIS Kubernetes Benchmark default-deny).

### Internal

- **Rust dependency refresh**: opentelemetry 0.31 → 0.32 across `opentelemetry`, `opentelemetry_sdk`, `opentelemetry-otlp`; kube-rs 3.0 → 3.1 and the rest of the lockfile via `cargo update`.
- **CLI dependency refresh** via `uv lock --upgrade`: pydantic 2.12 → 2.13, typer 0.24 → 0.25, requests 2.32 → 2.34, urllib3 2.6 → 2.7, ruff 0.15.5 → 0.15.12, etc. `rich` constraint relaxed from `<14.0.0` to `<16.0.0`; locked at 15.0.0.
- **CI**: pytest 8 → 9, kind 0.18 → 0.27, kubectl 1.26.3 → 1.32.2, kindest/node v1.32.2, Cilium 1.14.3 → 1.19.3, cilium-cli v0.15.11 → v0.19.2.
- **GitHub Actions**: bumped to Node 24-capable versions ahead of the September 2026 Node 20 deprecation — `actions/checkout` v4→v6, `actions/setup-python` v4→v6, `actions/upload-artifact` v4→v7, `actions/download-artifact` v4→v8, `docker/login-action` v3→v4, `docker/metadata-action` v5→v6, `docker/setup-buildx-action` v3→v4, `docker/setup-qemu-action` v3→v4, `docker/build-push-action` v6→v7, `astral-sh/setup-uv` v2→v7.
- **Dependabot config**: replaced the dead `pip /operator` ecosystem (Python operator gone in v0.7.0) with `cargo /operator`.

### Cilium example

- Rewrote `operator/examples/cilium-tcp-egress-restrictions/tcp-egress-netpol.yaml` to use `toEntities: [kube-apiserver]` instead of `toServices: [kubernetes]`. Cilium 1.17+ changed how `toServices` matching interacts with kube-proxy DNAT — the new rule works on Cilium 1.16+ and is the idiomatic post-1.17 pattern.

## 0.8.0

### Features

- **Default probe resource requests/limits** — The operator now applies a configurable `resources` block to every probe Job it creates. Set `probeConfig.resources` in the Helm chart values and the chart wires it through to the operator via the new `PROBE_RESOURCES` env var. Closes [#147](https://github.com/hardbyte/netchecks/issues/147).

- **Source IP binding for TCP, HTTP, and DNS probes** — All three probe types now accept a `--source-ip` CLI flag (and matching `source-ip` config field for `netcheck run`). The probe binds its outgoing socket to the given local address, which is useful when a host has multiple interfaces and you want to verify a specific egress path. Closes [#70](https://github.com/hardbyte/netchecks/issues/70).

### Operator / Helm Chart

- Helm chart version bumped to 0.2.2.
- New env var `PROBE_RESOURCES` (JSON-encoded `ResourceRequirements`). Empty / unset / malformed values are treated as no resources stanza (cluster default).

### Documentation / Site

- Bumped `next` 14.2.32 → 14.2.35 in the docs site for SNYK-JS-NEXT-14400636 (Next.js high-severity deserialization vuln).

## 0.7.0

### Major Changes

- **Operator rewritten from Python to Rust** — The Kubernetes operator has been completely replaced with a Rust implementation using [kube-rs](https://kube.rs/) 3.0. This brings significantly lower memory usage (~5MB vs ~50MB), faster startup, and compile-time type safety. The operator container now uses a distroless base image (`chainguard/static`).

- **TCP probe type** — New `tcp` probe for testing raw socket connectivity. Available as a CLI command (`netcheck tcp --host <host> --port <port>`) and in NetworkAssertion rules. Useful for verifying non-HTTP services and network policy enforcement.

### Features

- **Status conditions on NetworkAssertion** — The operator now writes reconciliation status back to the NetworkAssertion resource. Visible via `kubectl get nas` (Ready/Reason columns) and `kubectl describe`. Conditions report `Reconciled=True` with probe result summaries, or `Reconciled=False` with error details for invalid specs or API errors.

- **Event-driven CronJob processing** — The controller now watches CronJob changes (`.owns(cronjobs)`), so scheduled assertion results are processed via events rather than polling. The periodic safety-net requeue interval has been relaxed from 60s to 300s.

- **Structured JSON logging** — Operator logs are emitted as structured JSON via the `tracing` crate, with configurable log levels via `RUST_LOG` environment variable.

- **OTLP metrics export** — Optional OpenTelemetry metrics (reconciliation duration, probe duration, assertion counts, PolicyReport updates) exported when `OTEL_EXPORTER_OTLP_ENDPOINT` is set.

- **Health endpoints** — New `/livez` and `/readyz` endpoints (with `/healthz` compatibility) for Kubernetes probes.

### Bug Fixes

- **PolicyReport server-side apply** — Removed invalid `scope.apiGroup` field from PolicyReport data that caused 500 errors with the v1alpha2 CRD schema. Extended fallback to handle both 422 and 500 responses.

- **PolicyReport summary format** — Summary now omits zero-valued counts (e.g. no `fail` key when all probes pass), matching the original operator behavior and integration test expectations.

- **Multi-platform Docker build** — Fixed BuildKit cache mount collisions between amd64 and arm64 builds by using platform-specific cache IDs. Prevents `.cargo-ok: File exists` errors.

### Operator / Helm Chart

- Helm chart version bumped to 0.2.1.
- CRD updated with `subresources: status: {}` to enable the status subresource endpoint.
- New printer columns on `kubectl get networkassertions`: Schedule, Ready, Reason, Status.
- Tighter RBAC — removed Kopf-specific permissions (kopf.dev, apiextensions.k8s.io, admissionregistration.k8s.io).
- Operator configuration via environment variables: `PROBE_IMAGE_REPOSITORY`, `PROBE_IMAGE_TAG`, `PROBE_IMAGE_PULL_POLICY`, `POLICY_REPORT_MAX_RESULTS`.

### Breaking Changes

- **CRD upgrade required** — The NetworkAssertion CRD now includes the status subresource. Existing clusters must re-apply the CRD (`kubectl apply -f crds/networkassertions.yaml`) since Helm does not update CRDs on `helm upgrade`.
- **Operator image changed** — The operator container image is now built from Rust instead of Python. The image name (`ghcr.io/hardbyte/netchecks-operator`) is unchanged.
- **Removed Kopf peering CRDs** — The operator no longer uses `ClusterKopfPeering` or `NamespacedKopfPeering` resources.

### Testing

- 49 unit tests for the Rust operator (CRD deserialization, rule transforms, job/cronjob building, result summarization, status conditions, observability, config loading).
- TCP probe unit tests and integration test manifests.
- CI updated with Rust toolchain job (fmt, clippy, cargo test).

## 0.6.0

Previous release. See [GitHub releases](https://github.com/hardbyte/netchecks/releases) for details.
