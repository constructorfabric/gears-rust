# Security Policy

## Reporting Vulnerabilities

**Do NOT report security vulnerabilities through public GitHub issues.**

Report vulnerabilities via:

1. **GitHub Security Advisories**: Report privately at [constructorfabric/gears-rust/security/advisories/new](https://github.com/constructorfabric/gears-rust/security/advisories/new)
2. **Direct Contact**: Email the Constructor Fabric team (contact@constructorfabric.org) and [maintainers](MAINTAINERS.md) directly

### Required Information

- Vulnerability type
- Affected source file paths
- Source location (tag/branch/commit or URL)
- Reproduction steps
- Configuration requirements (if any)
- Proof-of-concept code (if available)
- Impact assessment

### Response Timeline

- Acknowledgment: 48 hours
- Fix target: 7-90 days from receipt of the report, depending on severity
- Credit: Provided in security advisory (unless anonymity requested)

## Developer Security Practices

- Review [Security Practices](docs/security/SECURITY.md)
- Review [Security Guidelines](guidelines/SECURITY.md) for coding standards
- Maintainers, CI administrators and release publishers: follow the [Security Guide for Privileged Roles](docs/security/MAINTAINER_SECURITY.md)

## Incidents in Project Infrastructure

A leaked publishing token, an unexpected release or a compromised maintainer account is handled under the [Incident Response Plan](docs/security/INCIDENT_RESPONSE.md). Report a suspicion privately, as for a vulnerability.

## Disclosure Process

1. Fix merged into `main`
2. Patch release published at once, by merging the release-plz Release PR ([release automation](docs/RELEASING.md))
3. Security advisory published, naming the affected and the patched versions
4. Notification through the advisory and the GitHub release notes

Publishing the advisory is the public disclosure: it follows the patch release, with no separate update window.

The operational procedure — roles, the private-fork flow, verification before merge, and publication — is in [Handling a private security advisory](docs/security/advisory-handling.md).
