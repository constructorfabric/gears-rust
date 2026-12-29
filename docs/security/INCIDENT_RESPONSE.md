# Incident response for project infrastructure

This plan covers incidents in the gears-rust project itself: its releases, its publishing credentials, its repository and the accounts of people with privileged rights. A vulnerability in gears code is handled through the [security policy](../../SECURITY.md) and a private security advisory. Incidents in a deployment of gears belong to whoever operates it.

## Roles

| Role | Who | Backup |
|---|---|---|
| Incident lead: decides, coordinates and communicates | _to be named by the maintainers_ | _to be named_ |
| Organization owner: removes access, rotates organization secrets | _to be named_ | _to be named_ |
| Release owner: yanks or withdraws releases | _to be named_ | _to be named_ |

Anyone who suspects an incident tells the incident lead, or the backup if the lead does not answer within one hour. While the table names no lead, they tell the [maintainers](../../MAINTAINERS.md) or write to contact@constructorfabric.org, as the [security policy](../../SECURITY.md) describes; the maintainers then name the lead and the other role holders for that incident. Use a private channel, never a public issue.

## What counts as an incident

- A publishing token, CI secret or signing credential is exposed or used unexpectedly.
- A release, tag, crate, image or chart was published that the maintainers did not intend, or its content or signature does not match the source.
- An account with privileged rights is compromised or acts unexpectedly.
- Malicious code is merged, or a workflow or runner is abused.
- A self-hosted runner shows signs of compromise.

## First hour

1. **Contain.** Revoke or rotate the affected token or secret. Suspend the affected account's access. Disable the affected workflow or take the runner offline.
2. **Stop the spread.** Stop any release in progress. Preserve the affected Git tag names and target SHAs, GitHub release and asset IDs, asset checksums and supporting evidence. Then remove or quarantine the affected Git tags and release assets. Yank affected crate versions (`cargo yank --version <v> <crate>`). Record each affected image and chart digest, then delete the corresponding GHCR package version.
3. **Preserve evidence.** Export the relevant organization audit log entries and workflow run logs before they expire or are deleted, and keep them with the digests from step 2.
4. **Record.** Open the incident record (see [below](#incident-record)) with the time of detection and every action taken.

## Afterwards

- Fix the cause, then publish clean releases.
- Tell users through a GitHub Security Advisory when they may be affected, with the affected versions and what to do.
- Within two weeks, review the incident: what happened, why it was possible, and which control changes. Update this plan and the [guide for privileged roles](MAINTAINER_SECURITY.md) when needed.

## Incident record

Keep a record for every incident, including false alarms, in a private security advisory of this repository or in the maintainers' private channel. Each entry has the detection time, the reporter, a summary, the actions with times, the affected versions and the follow-up. After resolution, publish a summary when users were affected.

The incident lead tests this plan once a year with a short tabletop exercise, for example "a crates.io token appears in a public log". They record the date and the findings in the record.
