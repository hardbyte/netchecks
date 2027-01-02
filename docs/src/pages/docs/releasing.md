---
title: Release
description: How to release a new version of Netchecks
---

## Releasing Netchecks

Netchecks is released via GitHub Actions. To make a release

- Update `version` in `pyproject.toml` (CLI) and `operator/Cargo.toml` (operator), along with
  `uv.lock` and `operator/Cargo.lock`, and `version` and `appVersion` in `operator/charts/netchecks/Chart.yaml`. The CLI, operator and `appVersion` must match. `scripts/check_versions.py` checks this.
- Regenerate `operator/manifests/deploy.yaml` with `operator/create-static-manifests.sh`, and move the unreleased entries
  in `CHANGELOG.md` under the new version.
- Make a PR against the `main` branch, merge it, and wait for CI on `main` to pass.
- Push the tag `v<semver>`. The release workflow publishes the images, the PyPI package, the Helm chart and the GitHub
  release. Don't publish a GitHub release by hand to create the tag, because that makes it public before any check has run.

The docs site deploys from `main`, so it can describe features that aren't released yet. Say which version adds them
with a `before` tag, as `docs/src/pages/docs/network-matrix.md` does. The note stays true after the release, so a release
needs no change to the docs.

Note that the version needs to follow [semantic versioning](https://semver.org/).
