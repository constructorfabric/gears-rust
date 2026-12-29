# Releasing Artifacts: the Build Process per Artifact Class

Status: **maintained build description**, dated **2026-12-15**, verified against commit [`22b9f3659`](https://github.com/constructorfabric/gears-rust/commit/22b9f36598d6fb8c41537960f1f022e1b8ac2a51) (branch `main`) · **Owner: CI and release maintainers** · Approval record: [Document control and record](#document-control-and-record) · Sources for every claim: [Sources](#sources) and the links in each section.

Framework mapping: OWASP SAMM 2.2 [I-SB-A, Secure Build — Build Process Definition](https://owaspsamm.org/model/implementation/secure-build/stream-a/), Level 1 · NIST SSDF 1.1 [PO.3.1, PO.3.3](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16) (p. 16) and [PW.6.1, PW.6.2](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23) (p. 23) · NIST SP 800-53 Rev. 5 [SA-10](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=300) (p. 300).

This document describes, for each artifact class the repository publishes — **crates**, **container images** and **Helm charts** — the build steps, the tools and their versions, the security checks that run on the build, the records the build keeps, and how a published artifact is identified. It is the companion to [RELEASING.md](RELEASING.md) (the crate release flow and its policies) and [deploy/README.md](../deploy/README.md) (the image + chart pipeline and operator-side verification); one automated pipeline produces all three classes. The description is checked against the newest published release of each class — [Checking the newest release of each class](#checking-the-newest-release-of-each-class) records that check with its commands and results.

## Table of Contents

- [Artifact classes](#artifact-classes)
- [The release pipeline](#the-release-pipeline)
- [Crates](#crates)
- [Container images](#container-images)
- [Helm charts](#helm-charts)
- [Checking the newest release of each class](#checking-the-newest-release-of-each-class)
- [Document control and record](#document-control-and-record)
- [Sources](#sources)

## Artifact classes

| Class | What is published | Published to | Built by | Identity of a published artifact |
|---|---|---|---|---|
| **Crate** | Every publishable workspace crate under `gears/**` and `libs/**` | crates.io ([RELEASING.md, "What gets published"](RELEASING.md#what-gets-published)), plus a git tag per crate and a GitHub Release per `gears/**` crate — the `libs/**` crates share the single `cf-gears-toolkit` Release ([RELEASING.md, "What gets a changelog and a GitHub Release"](RELEASING.md#what-gets-a-changelog-and-a-github-release)) | the `release` job of [`release-plz.yml`](../.github/workflows/release-plz.yml) | the SHA-256 checksum the registry records for the `.crate` archive, plus the per-crate git tag `<crate>-v<version>` in this repository |
| **Container image** | One image per component with an `image` recipe in [`deploy/components.yaml`](../deploy/components.yaml) | `ghcr.io/constructorfabric/<component>` ([GHCR docs](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry)) | the `image` job of [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) | the OCI digest of the image index, a keyless [cosign](https://docs.sigstore.dev/cosign/signing/overview/) signature on that digest, and attached SBOM + provenance attestations |
| **Helm chart** | One chart per component (gear charts, and the `toolkit-platform` umbrella) | `oci://ghcr.io/constructorfabric/charts/<component>` ([Helm OCI docs](https://helm.sh/docs/topics/registries/)) | the `chart` job of [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) | the OCI digest reported by `helm push`, and a keyless cosign signature on that digest |

The components on record are `flight-control`, `hello`, `api-contracts`, `api-contracts-consumer` (image + chart each) and the `toolkit-platform` umbrella (chart only) ([`deploy/components.yaml`](../deploy/components.yaml), [deploy/README.md, "Adding a gear"](../deploy/README.md#adding-a-gear)). Which crates reach crates.io is decided by the crate manifests alone — `apps/**`, `examples/**` and `tools/**` are configured unpublishable, and `make check-release-config` fails CI if that drifts ([RELEASING.md, "What gets published"](RELEASING.md#what-gets-published)); the four image components' crates are additionally marked `git_only` in [`release-plz.toml`](../release-plz.toml), so release-plz versions and tags them without a crates.io publish, which is what still puts them on the publish pipeline.

## The release pipeline

One push to `main` can publish all three classes in a single workflow run
([`release-plz.yml`](../.github/workflows/release-plz.yml)):

1. **`release` (Publish crates)** — `release-plz release` publishes every crate whose
   manifest version is not yet on crates.io, in dependency order, and creates the git tags
   and GitHub Releases. The job makes up to three attempts (one initial run and at most
   two retries); a retry-safe tag snapshot and
   collection by [`tools/scripts/release_retry.py`](../tools/scripts/release_retry.py)
   makes an interrupted publish self-healing on the next push
   ([RELEASING.md, "How the flow works"](RELEASING.md#how-the-flow-works)). The job
   enters the [`ci-trusted` environment](../.github/workflows/release-plz.yml) and
   publishes with the `CRATES_IO_TOKEN` secret; a dedicated GitHub App token
   (`gears-rust-release`) is used for the repository API where configured.
2. **`plan-publish` (Plan publish)** —
   [`tools/scripts/resolve_release.py plan`](../tools/scripts/resolve_release.py) turns
   release-plz's `releases` output into a `{component, version}` matrix, joined against
   [`deploy/components.yaml`](../deploy/components.yaml) (non-image crates drop out).
3. **`publish` (Publish Images & Charts)** — for each matrix entry, the reusable workflow
   [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) builds and
   pushes the image ([image job](../.github/workflows/publish-artifacts.yml)) and then
   the chart ([chart job](../.github/workflows/publish-artifacts.yml)). The
   `toolkit-platform` umbrella has no crate, so it is published by a manual
   `workflow_dispatch` of the same workflow ([deploy/README.md, "Platform (manual)"](../deploy/README.md#platform-manual)).

New versions reach `main` through the **Release PR**: the `release-pr` job opens or updates
it with the version bumps and the changelog, running `cargo-semver-checks` per crate
([RELEASING.md, "Release PR blocked by the semver check"](RELEASING.md#release-pr-blocked-by-the-semver-check)).
Merging it is the maintainer's release decision ([RELEASING.md, "Safety checks"](RELEASING.md#safety-checks)),
and the merge's push is what starts the publish above.

## Crates

**Build steps.** On the merge push, the `release` job checks out the pushed commit
([`release-plz.yml`](../.github/workflows/release-plz.yml)), cleans the runner's cargo
state, installs the pinned toolchain, and runs `release-plz release`: for each crate whose
manifest version is missing from crates.io, cargo packages and publishes it in dependency
order, then the crate is tagged `<crate>-v<version>` and its GitHub Release is created
(the records are listed below). `cargo publish` compiles every crate, so a crate that does
not build cannot be published; the published manifest is cargo's rewritten view of the
source commit (workspace inheritance resolved to concrete values), not a byte-copy of the
committed file ([RELEASING.md, "Safety checks"](RELEASING.md#safety-checks)).

**Tools and versions.** The exact version of each tool is read from the file that holds
it — this table links that file and names what keeps the pin current, so the row does not
repeat a value that moves:

| Tool | Version held at | Kept current by |
|---|---|---|
| release-plz (action) | the annotated `uses:` pin in [`release-plz.yml`](../.github/workflows/release-plz.yml) | the `github-actions` ecosystem of [`.github/dependabot.yml`](../.github/dependabot.yml) (weekly; major bumps individual, minor/patch grouped) |
| Rust toolchain (+ `rustfmt`, `clippy`, `rust-src`) | [`rust-toolchain.toml`](../rust-toolchain.toml) — CI and the publish job install exactly it | the pinned file; a toolchain move is a reviewed change, and the Docker builder image must move with it ([`make docker-pins`](../gears-rust.mk)) |
| Go (build-time only, FIPS crates) | the `go-version:` input in [`release-plz.yml`](../.github/workflows/release-plz.yml) | reviewed change under the [FIPS toolchain page](security/fips/TOOLCHAIN.md) bump policy |
| protoc | the `tool:` input of the `taiki-e/install-action` step in [`release-plz.yml`](../.github/workflows/release-plz.yml) | reviewed change (no ecosystem covers an action's `tool:` input; the action's own pin is Dependabot's) |
| actions/checkout | the `uses:` pin in [`release-plz.yml`](../.github/workflows/release-plz.yml) | the `github-actions` ecosystem (as above) |

**Security checks that run.**

- In the release path itself: `cargo publish` compiles every published crate, and
  `cargo-semver-checks` runs on every Release PR per crate with changes
  ([RELEASING.md, "Safety checks"](RELEASING.md#safety-checks),
  ["Release PR blocked by the semver check"](RELEASING.md#release-pr-blocked-by-the-semver-check)).
  The release configuration itself — who may be published, who gets a changelog and a
  Release, dev-dependency cycles — is checked by `make check-release-config` in the
  `repo-checks` job of [`ci.yml`](../.github/workflows/ci.yml)
  ([`tools/scripts/check_release_config.py`](../tools/scripts/check_release_config.py)).
- On the source a release is built from: CI runs on every push to `main`
  ([`ci.yml`](../.github/workflows/ci.yml)), and the security-relevant jobs include
  `cargo clippy` at the workspace deny level with two supply-chain steps ("No unpinned
  database container images", "Application crypto stays behind the facade"), the
  `security` job's `cargo-deny` check of dependency advisories and licenses, the test and
  integration suites including the FIPS verification lanes on three platforms, the
  architecture lints, CodeQL analysis of the Rust code, and ClusterFuzzLite fuzzing on
  pull requests. The release workflow itself runs no tests and does not block on CI — that
  scoping, and where CI then covers the published tip, is documented in
  [RELEASING.md, "Safety checks"](RELEASING.md#safety-checks).

**Records the build keeps.** The crates.io version record (checksum, publish timestamp,
yank state — one example is linked in the dated record below); the per-crate git tag in
this repository; the GitHub Release page for crates under the
per-path changelog rule ([RELEASING.md, "What gets a changelog and a GitHub Release"](RELEASING.md#what-gets-a-changelog-and-a-github-release));
the crate's section in [`CHANGELOG.md`](../CHANGELOG.md) under the same rule; the
Release PR with its review trail; and the workflow run with its logs, including the
tag snapshot and collection records of
[`tools/scripts/release_retry.py`](../tools/scripts/release_retry.py).

**How a published crate is identified.** crates.io records the SHA-256 checksum of the
published `.crate` archive at publish time, and Cargo locks that checksum for downstream
consumers ([Cargo book, publishing](https://doc.rust-lang.org/cargo/reference/publishing.html)).
A consumer re-verifies a download the way the dated
[record](#checking-the-newest-release-of-each-class) shows: read the checksum from the
registry metadata, download the archive, compare the SHA-256. The registry checksum plus
the repository's `<crate>-v<version>` tag pin both the distributed archive and the source
revision a release was built from.

## Container images

**Build steps.** For each released component, the `image` job of
[`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml):

1. **Resolve** — [`tools/scripts/resolve_release.py`](../tools/scripts/resolve_release.py)
   maps the component + version (from the release matrix, or explicit inputs for a manual
   publish) to its Dockerfile, build arguments and the git ref of its release tag
   ([deploy/README.md, "Releasing"](../deploy/README.md#releasing)).
2. **Build from the release tag** — the job checks out that tag ref, so an image is built
   from the released version's source, not from whatever `main` is at build time
   ([`publish-artifacts.yml`, `image` job](../.github/workflows/publish-artifacts.yml)).
3. **Build and push** — Docker Buildx builds `linux/amd64` and pushes
   `ghcr.io/constructorfabric/<component>:<version>` (plus `:latest` when the publish is
   the automatic one), with [SLSA v1 provenance](https://slsa.dev/provenance/v1)
   (`provenance: mode=max`) and an [SPDX](https://spdx.dev/) SBOM attached to the image as
   attestations ([`publish-artifacts.yml`, "Build and push"](../.github/workflows/publish-artifacts.yml)).
4. **Sign** — `cosign sign --yes` signs the pushed digest with the runner's GitHub OIDC
   identity (keyless); the signature is stored in the registry, and the job writes the
   signed reference to its step summary.

**Tools and versions.** As with crates, the exact version is read from the file that
holds it:

| Tool | Version held at | Kept current by |
|---|---|---|
| docker/build-push-action, docker/metadata-action, docker/setup-buildx-action, docker/login-action | the annotated `uses:` pins in [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) | the `github-actions` ecosystem of [`.github/dependabot.yml`](../.github/dependabot.yml) |
| cosign | installed by the pinned `sigstore/cosign-installer` action in [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) | the `github-actions` ecosystem (the installer step pins the cosign release it fetches) |
| Base images | the digest-pinned `FROM` lines of [`deploy/docker/flight-control.Dockerfile`](../deploy/docker/flight-control.Dockerfile) and [`deploy/docker/oop-gear.Dockerfile`](../deploy/docker/oop-gear.Dockerfile) | digest pinning enforced by `make docker-pins` (fails CI on an unpinned `FROM`); the `docker` ecosystem of dependabot.yml refreshes the digests weekly as one grouped PR, while the `rust` builder version is excluded there and moves by hand together with [`rust-toolchain.toml`](../rust-toolchain.toml), which `make docker-pins` checks it against |

The job needs `id-token: write` for the OIDC-based signing and `packages: write` for the
push ([`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml)).

**Security checks that run.** The base images are digest-pinned and `make docker-pins`
fails CI on an unpinned `FROM` (and warns when the builder tag drifts from
[`rust-toolchain.toml`](../rust-toolchain.toml)) — the check runs in the
[`e2e.yml`](../.github/workflows/e2e.yml) workflow
([`gears-rust.mk`](../gears-rust.mk), [`tools/scripts/ci.py`](../tools/scripts/ci.py)).
The built source is the release tag's tree (step 2 above), which `main`'s CI has covered
as described under [Crates](#crates). At build time, provenance and an SBOM are attached;
at publish time, the digest is cosign-signed keylessly, which binds the artifact to the
signing workflow's identity. `helm lint`/`template` (chart side) run per PR in
[`helm.yml`](../.github/workflows/helm.yml).

**Records the build keeps.** The GHCR package page with its versions and digests
([`flight-control`](https://github.com/constructorfabric/gears-rust/pkgs/container/flight-control));
the attestation manifests in the registry (in-toto statements with the SPDX document and
the SLSA v1 provenance); the cosign signature manifest in the registry; the workflow run
with its logs and the `Signed …` step summary; and the release run of
[`release-plz.yml`](../.github/workflows/release-plz.yml) that maps the release to the
published components.

**How a published image is identified.** The immutable identity is the OCI digest of the
image index; the version tag points at it. The signature is verified against the signer
identity and OIDC issuer (no key to distribute) —
[deploy/README.md, "Verifying signatures"](../deploy/README.md#verifying-signatures).
The signer identity is the publishing workflow itself
(`.github/workflows/publish-artifacts.yml@refs/heads/main` on this repository) and the
issuer is GitHub Actions (`token.actions.githubusercontent.com`). The SBOM and provenance
are inspected with `docker buildx imagetools inspect <image>`
([deploy/README.md, "Verifying signatures"](../deploy/README.md#verifying-signatures)).

## Helm charts

**Build steps.** The `chart` job of [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml)
runs after the image job succeeded (a chart that deploys an image is not published for a
release whose image failed):

1. Install the pinned Helm and cosign, log in to GHCR.
2. Vendor the `toolkit-common` library chart into every dependent chart with
   [`tools/scripts/update-helm-deps.sh`](../tools/scripts/update-helm-deps.sh)
   ([deploy/README.md, "Helm charts"](../deploy/README.md#helm-charts)).
3. For a gear chart, stamp `image.tag` to the release version (the committed value is a
   placeholder); the umbrella keeps its committed pins.
4. `helm package --version <v> --app-version <v>`, then `helm push` to
   `oci://ghcr.io/constructorfabric/charts`; the job reads the digest from the push output
   and fails if `helm push` did not report one.
5. `cosign sign --yes` signs that digest, keylessly as with images.

**Tools and versions.** As with the other classes, the exact version is read from the
file that holds it:

| Tool | Version held at | Kept current by |
|---|---|---|
| Helm | the `HELM_VERSION` / `HELM_SHA256` constants of the chart job in [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml) and of [`helm.yml`](../.github/workflows/helm.yml) — the download is checked against the SHA at install | reviewed change (a run-step download is outside every ecosystem; the two workflows' constants must move together) |
| cosign | installed by the pinned `sigstore/cosign-installer` action (as with images) | the `github-actions` ecosystem of [`.github/dependabot.yml`](../.github/dependabot.yml) |
| yq | the runner image (the workflow installs or pins nothing) | the GitHub runner image releases |

**Security checks that run.** `helm lint` and `helm template` run on the library, umbrella
and every gear chart on pull requests ([`helm.yml`](../.github/workflows/helm.yml));
the vendoring script runs on every build (step 2); the digest guard (step 4) fails the job
when the pushed chart digest is not reported; and the chart digest is cosign-signed
(keyless). The chart's `image.tag` is stamped to the release being published, so a chart
and its image name the same version
([`publish-artifacts.yml`, chart job](../.github/workflows/publish-artifacts.yml)).

**Records the build keeps.** The chart OCI artifact under `charts/<component>` in GHCR,
pushed by the job ([`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml));
the digest line in the workflow log (enforced by the job); the cosign signature manifest
in the registry; and the workflow run with its logs and step summary.

**How a published chart is identified.** The digest reported by `helm push` is the
identity, and the signature is verified the same way as images, against the `charts/`
path ([deploy/README.md, "Verifying signatures"](../deploy/README.md#verifying-signatures)).

## Checking the newest release of each class

The newest release of each class, as of **2026-12-15**, and the checks this document's
description was verified with. How "newest" was determined:

- **Crate class** — the repository's newest 100 GitHub Releases break down by day as 94
  on 2026-12-09 — the newest 2026-12-09T22:50:18Z — and 6 on 2026-12-03, none newer
  (check: `gh api 'repos/constructorfabric/gears-rust/releases?per_page=100'`, grouping
  `created_at` by day). GitHub Releases cover the `gears/**` crates one per crate, while
  every `libs/**` crate is folded into the single `cf-gears-toolkit` release and has no
  Release of its own ([RELEASING.md, "What gets a changelog and a GitHub Release"](RELEASING.md#what-gets-a-changelog-and-a-github-release)),
  so the crates.io record of every publishable `libs/**` crate of
  [`release-plz.toml`](../release-plz.toml) was read too (2026-12-16). The newest
  crates.io publish time of the batch, and overall, is
  `cf-gears-le-issue-admission-plugin` `0.1.7` at
  2026-12-09T22:50:16Z ([registry metadata](https://crates.io/api/v1/crates/cf-gears-le-issue-admission-plugin/0.1.7)),
  then the registry metadata per crate; the newest `libs/**` publish is
  `cf-gears-toolkit-durable-execution` `0.2.3` at
  2026-12-09T22:47:07Z ([registry metadata](https://crates.io/api/v1/crates/cf-gears-toolkit-durable-execution/0.2.3)),
  earlier than it.
- **Image and chart classes** — the newest publish run
  ([run 48408614904](https://github.com/constructorfabric/gears-rust/actions/runs/48408614904),
  started 2026-12-09T21:23Z) built the images and charts of `api-contracts` `0.1.9`,
  `api-contracts-consumer` `0.1.9`, `hello` `0.1.9` and `flight-control` `0.1.10`, all
  green; the GHCR tag lists of those packages show these as the newest version tags; the
  actions list of [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml)
  shows no manual dispatch run. Check: `gh api repos/constructorfabric/gears-rust/actions/runs/48408614904/jobs`,
  the `tags/list` call of each package, and
  `gh api repos/constructorfabric/gears-rust/actions/workflows/publish-artifacts.yml/runs`.

| Class | Artifact checked | Identity recorded | Check run on 2026-12-15 | Result |
|---|---|---|---|---|
| Crate | `cf-gears-le-issue-admission-plugin` `0.1.7`, published 2026-12-09T22:50:16Z | registry checksum `61b119da7729b60e89f0c015793c6bc6d82366ccbcbcd83cb659696d01e6f46c` | the crate check below, on the [registry metadata](https://crates.io/api/v1/crates/cf-gears-le-issue-admission-plugin/0.1.7) and the downloaded archive | the SHA-256 of the downloaded `.crate` equals the registry checksum; version not yanked |
| Image | `ghcr.io/constructorfabric/flight-control:0.1.10` | index digest `sha256:f0eabd364245ed3ab59d1db7b48077ce2bf4ff1f0341e0ef7d4e1865347c059d`, amd64 child `sha256:a79bc84decde8d574239e8cde3916d523bb056f39fd0a4febe6ec730854896af` | `docker buildx imagetools inspect` (index, attestation manifest, layer predicate types) and the [Container images](#container-images) signature check | signature verified against the live Sigstore trust root; the attestation manifest carries two in-toto statement layers — an [SPDX](https://spdx.dev/) document and [SLSA v1 provenance](https://slsa.dev/provenance/v1); the signing certificate's SAN names the publishing workflow at `refs/heads/main` (see [Container images](#container-images)), the OIDC issuer is GitHub Actions, and the signature carries a Rekor transparency-log entry |
| Chart | `ghcr.io/constructorfabric/charts/flight-control:0.1.10` | digest `sha256:f386d3edcc0e2fcf30f0196aaced60b1223c1afb01e16beb55bc50d46cd0cadf` | the [Helm charts](#helm-charts) signature check | signature verified, same signer identity and issuer as the image |

The crate check, as run on 2026-12-15:

```bash
curl -fsSL https://crates.io/api/v1/crates/cf-gears-le-issue-admission-plugin/0.1.7 | jq -r .version.checksum
curl -fsSL -o crate.crate https://static.crates.io/crates/cf-gears-le-issue-admission-plugin/cf-gears-le-issue-admission-plugin-0.1.7.crate
shasum -a 256 crate.crate    # equal to the registry checksum
```

Records behind the table: the release page
([`cf-gears-le-issue-admission-plugin-v0.1.7`](https://github.com/constructorfabric/gears-rust/releases/tag/cf-gears-le-issue-admission-plugin-v0.1.7)),
the [crate registry metadata](https://crates.io/api/v1/crates/cf-gears-le-issue-admission-plugin/0.1.7)
and [archive](https://static.crates.io/crates/cf-gears-le-issue-admission-plugin/cf-gears-le-issue-admission-plugin-0.1.7.crate),
the [publish run](https://github.com/constructorfabric/gears-rust/actions/runs/48408614904),
the [flight-control image package](https://github.com/constructorfabric/gears-rust/pkgs/container/flight-control),
and the image release tag `cf-gears-flight-control-v0.1.10` at
[`dc4ad4ed1`](https://github.com/constructorfabric/gears-rust/commit/dc4ad4ed1e37385a246a384799d215eef68bd0d4).

A second sample, the `hello:0.1.9` image of the same run, verified with the same
signature check. The results apply to the artifacts named above; the commands re-run on
any version of any component.

## Document control and record

| Field | Record |
|---|---|
| Document owner | CI and release maintainers |
| Author and maintainer of record | @ainetx |
| First adopted | 2026-12-15 |
| Acknowledgement | Review and approval of the adopting pull request by the CI and release maintainers is the recorded acknowledgement; the merge commit carries its date. |
| Review cadence | Once a quarter, CI and release maintainers review [release workflow changes](../.github/workflows/) since the last review, reconcile the build descriptions and repeat the checks above against the newest release of each class. Keep each result in a separate dated record with the release and run links. |
| Between reviews | Follow the [release pipeline](#the-release-pipeline) links to the workflows at the release revision. Verify the artifact against its own build records. If evidence for a changed step is missing or predates the change, leave the changed step unverified until a run demonstrates it. |
| Frameworks | [OWASP SAMM 2.2, I-SB-A](https://owaspsamm.org/model/implementation/secure-build/stream-a/), Level 1; [NIST SSDF 1.1, PO.3.1 / PO.3.3 (p. 16)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16), [PW.6.1 / PW.6.2 (p. 23)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23); [NIST SP 800-53 Rev. 5, SA-10 (p. 300)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=300) |

## Sources

Every factual statement above links its source inline: the workflow files, scripts and
manifests that define the pipeline for process claims, and the registry, repository and
standards pages for release and identity claims. The sources behind the sections:

- Pipeline definitions: [`release-plz.yml`](../.github/workflows/release-plz.yml),
  [`publish-artifacts.yml`](../.github/workflows/publish-artifacts.yml),
  [`release-plz.toml`](../release-plz.toml),
  [`deploy/components.yaml`](../deploy/components.yaml),
  [`tools/scripts/resolve_release.py`](../tools/scripts/resolve_release.py),
  [`tools/scripts/release_retry.py`](../tools/scripts/release_retry.py),
  [`tools/scripts/update-helm-deps.sh`](../tools/scripts/update-helm-deps.sh)
- Repository documentation: [RELEASING.md](RELEASING.md) (flow, publish rules, safety
  checks, semver check), [deploy/README.md](../deploy/README.md) (chart layout,
  automatic and manual releases, signature verification),
  [CHANGELOG.md](../CHANGELOG.md)
- Build inputs: [`rust-toolchain.toml`](../rust-toolchain.toml),
  [`deploy/docker/flight-control.Dockerfile`](../deploy/docker/flight-control.Dockerfile),
  [`deploy/docker/oop-gear.Dockerfile`](../deploy/docker/oop-gear.Dockerfile),
  [`gears-rust.mk`](../gears-rust.mk) (`make docker-pins`, `make check-release-config`),
  [`tools/scripts/check_release_config.py`](../tools/scripts/check_release_config.py),
  [`tools/scripts/ci.py`](../tools/scripts/ci.py)
- CI checks on the built source: [`ci.yml`](../.github/workflows/ci.yml) (clippy with
  the container-pin and crypto-facade steps, cargo-deny, test/FIPS/architecture-lint jobs),
  [`codeql.yml`](../.github/workflows/codeql.yml),
  [`clusterfuzzlite.yml`](../.github/workflows/clusterfuzzlite.yml),
  [`helm.yml`](../.github/workflows/helm.yml),
  [`e2e.yml`](../.github/workflows/e2e.yml) (docker-pins job)
- Release records (the dated snapshot's records are linked in
  [Checking the newest release of each class](#checking-the-newest-release-of-each-class)):
  [repository releases](https://github.com/constructorfabric/gears-rust/releases),
  [dependabot.yml](../.github/dependabot.yml) (the `docker`, `github-actions` and `cargo`
  ecosystems behind the version rows)
- Standards: [OWASP SAMM 2.2, I-SB-A](https://owaspsamm.org/model/implementation/secure-build/stream-a/);
  [NIST SP 800-218 (SSDF 1.1)](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf),
  [PO.3.1 / PO.3.3, p. 16](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=16),
  [PW.6.1 / PW.6.2, p. 23](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-218.pdf#page=23);
  [NIST SP 800-53 Rev. 5, SA-10, p. 300](https://nvlpubs.nist.gov/nistpubs/SpecialPublications/NIST.SP.800-53r5.pdf#page=300);
  [SLSA provenance v1](https://slsa.dev/provenance/v1); [SPDX](https://spdx.dev/);
  [Sigstore cosign keyless signing](https://docs.sigstore.dev/cosign/signing/overview/);
  [Cargo book, publishing](https://doc.rust-lang.org/cargo/reference/publishing.html);
  [GitHub Container Registry](https://docs.github.com/en/packages/working-with-a-github-packages-registry/working-with-the-container-registry);
  [Helm OCI registries](https://helm.sh/docs/topics/registries/)
