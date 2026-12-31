---
description: "Why the GitLab-shaped routes of the gitlab-mirror gear keep GitLab's paths and error bodies instead of the platform's."
status: proposed
date: 2026-12-23
---

# Keep GitLab's Paths and Error Bodies on the GitLab-Shaped Routes

**ID**: `cpt-cf-gitlab-mirror-adr-gitlab-shaped-routes`

<!-- toc -->

- [Context and Problem Statement](#context-and-problem-statement)
- [Decision Drivers](#decision-drivers)
- [Considered Options](#considered-options)
- [Decision Outcome](#decision-outcome)
  - [Consequences](#consequences)
  - [Confirmation](#confirmation)
- [Pros and Cons of the Options](#pros-and-cons-of-the-options)
  - [GitLab's paths and errors on the GitLab-shaped routes only](#gitlabs-paths-and-errors-on-the-gitlab-shaped-routes-only)
  - [The platform's paths and errors everywhere](#the-platforms-paths-and-errors-everywhere)
  - [GitLab's paths with the platform's errors](#gitlabs-paths-with-the-platforms-errors)
- [More Information](#more-information)
- [Traceability](#traceability)

<!-- /toc -->

## Context and Problem Statement

A program written for GitLab's REST API must be able to read from the mirror by changing only its base URL and its credentials. Two platform rules stand against that: lint DE0801 wants the version at the start of a path, and errors must have the platform's RFC 9457 problem body. GitLab has `/api/v4` later in the path and answers errors with `{"message":"404 Project Not Found"}`.

## Decision Drivers

* Existing GitLab clients must work without new code
* Clients of the platform expect one error format
* An exception must be small and easy to recognise

## Considered Options

* GitLab's paths and errors on the GitLab-shaped routes only
* The platform's paths and errors everywhere
* GitLab's paths with the platform's errors

## Decision Outcome

Chosen option: "GitLab's paths and errors on the GitLab-shaped routes only", because it is the only one that lets an existing client work unchanged.

The exception covers every route under `/gitlab-mirror/{connection}/api/v4/` and nothing else. For errors it covers only those that the gear's own code gives. The API gateway checks the login and the platform's limits before a request reaches the gear, and its errors keep the platform's problem body on these routes too. The gear's own API under `/gitlab-mirror/v1/` follows both rules. The maintainer of the gitlab-mirror gear owns the exception.

### Consequences

* The GitLab-shaped routes are registered in one module, and the exception to DE0801 is written there once, as GitHub Mirror does for its GitHub-shaped routes
* That module turns every error of the gear's own code into GitLab's body and status: an unknown project, a project the caller may not read, an unsupported filter, an internal error
* An error of the gateway, such as `401` for a missing login or `429` for too many requests, has the right status but not GitLab's body. A client that looks at the status works; one that reads `message` finds nothing
* The OpenAPI document describes GitLab's error body for these routes, and says that errors of the gateway have the platform's body
* The name `v1` cannot be used for a connection, because the gear's own API has it

### Confirmation

Tests call each GitLab-shaped route without the right to read, with an unknown project and with an unsupported filter, and compare status and body with GitLab's. A test through the gateway calls one of these routes without a login and expects `401` with the platform's problem body. A test checks that every other route of the gear answers with the platform's problem body.

## Pros and Cons of the Options

### GitLab's paths and errors on the GitLab-shaped routes only

* Good, because existing GitLab clients can read the data and the errors of the gear
* Good, because GitHub Mirror already keeps GitHub's paths in the same way
* Neutral, because GitHub Mirror answers errors with the platform's problem body, so for errors there is no example to follow
* Bad, because the gear has two error formats, and a GitLab-shaped route can answer with either, depending on who refused the request

### The platform's paths and errors everywhere

* Good, because there is no exception
* Bad, because no existing GitLab client works

### GitLab's paths with the platform's errors

* Good, because only one rule needs an exception
* Bad, because a client that reads `message` from an error finds nothing

## More Information

`guidelines/DESIGN_REVIEW.md` asks for an accepted ADR for each exception to a platform rule. This one is proposed and needs the approval of a maintainer.

The gateway could give GitLab's body on these routes as well. This was left out, because all gears share the gateway and it would have to know the error format of one of them.

## Traceability

- **PRD**: [PRD.md](../PRD.md)
- **DESIGN**: [DESIGN.md](../DESIGN.md)

This decision directly addresses:

* `cpt-cf-gitlab-mirror-fr-gitlab-api`: the base URL and the credentials are all a client has to change
* `cpt-cf-gitlab-mirror-interface-gitlab-rest`: the shape of paths and errors
