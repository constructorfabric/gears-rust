# Security guide for privileged roles

**Version 1.0** · applies to everyone who can merge into `main`, administer CI (workflows, runners, environments, secrets) or publish releases (crates.io, container images, Helm charts).

Contributors without these rights follow [CONTRIBUTING.md](../../CONTRIBUTING.md) and the [coding guidelines](../../guidelines/SECURITY.md). This guide covers what extra rights add: a stolen account or a careless merge can ship code to every user of gears.

## Before you receive the rights

1. Read this guide, the [security policy](../../SECURITY.md) and the [incident response plan](INCIDENT_RESPONSE.md).
2. Enable two-factor authentication on GitHub and on crates.io. Prefer a hardware key or passkey to SMS.
3. Record your acknowledgement (see [below](#acknowledgement-record)).

## Your account

- Use a strong, unique password and keep recovery codes offline.
- Review your personal access tokens, SSH keys, OAuth apps and GitHub Apps at least every quarter. Delete what you no longer use. Give tokens an expiry and the smallest scope.
- Never store a publishing token or a CI secret on a shared machine, in a repository, or in a chat.
- Report a lost device, a suspected phishing login or an unexpected security email from GitHub or crates.io to the incident lead at once, even if you are not sure.

## Reviewing and merging

- Approve only what you have read, on the final commit. Re-review after every new push.
- Treat changes to `.github/` (workflows, actions, runners, CODEOWNERS), `Cargo.toml`/`Cargo.lock`, `deny.toml`, build scripts (`build.rs`), proc macros and release configuration as security-sensitive: they run in CI or on users' machines. They need a second maintainer's review.
- In workflows, pin third-party actions to a full commit SHA, keep the top-level token read-only and grant write permissions only to the job that needs them. Never run untrusted PR code with secrets or a write token (`pull_request_target`, `workflow_run` with checkout of the PR head).
- A new dependency needs a reason in the PR: who maintains it, its licence, and why an existing dependency does not do the job.
- Do not discuss an unfixed vulnerability in a public issue, PR or commit message. Use a [private security advisory](https://github.com/constructorfabric/gears-rust/security/advisories/new).

## Releasing

- Releases go through release-plz and the publishing workflows, never from a personal machine with a personal token. See the [release process](../web-docs/contribute/release-process.md).
- Do not release while a known high-risk vulnerability affecting the released code is open, unless the maintainers decide so explicitly and record the decision in the release PR.
- If a release looks wrong (unexpected version, content or signature), stop and follow the [incident response plan](INCIDENT_RESPONSE.md).

## When you step back

Tell the maintainers when you no longer need a right. It is removed, and nobody needs a reason to ask for that. Maintainers review the list of privileged accounts at least every six months and remove inactive ones.

## Acknowledgement record

Add a row through a pull request when you receive a privileged right and again after each new version of this guide. The Git history is the record.

| GitHub handle | Rights | Guide version | Date |
|---|---|---|---|
| | | | |
