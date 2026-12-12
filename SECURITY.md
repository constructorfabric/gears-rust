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
- Fix target: 7-90 days from disclosure, depending on severity
- Credit: Provided in security advisory (unless anonymity requested)

## Developer Security Practices

- Review [Security Practices](docs/security/SECURITY.md)
- Review [Security Guidelines](guidelines/SECURITY.md) for coding standards
- Maintainers, CI administrators and release publishers: follow the [Security Guide for Privileged Roles](docs/security/MAINTAINER_SECURITY.md)

## Incidents in Project Infrastructure

A leaked publishing token, an unexpected release or a compromised maintainer account is handled under the [Incident Response Plan](docs/security/INCIDENT_RESPONSE.md). Report a suspicion privately, as for a vulnerability.

## Disclosure Process

1. Security advisory published
2. Patch release created
3. Notification via GitHub releases
4. Public disclosure after update window
