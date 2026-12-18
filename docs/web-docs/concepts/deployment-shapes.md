---
title: Deployment shapes
description: One codebase, three deployment shapes — single-node, multi-node over REST, and Kubernetes — chosen by configuration, not code changes.
sidebar:
  label: Deployment shapes
  order: 14
---

One codebase compiles into three deployment shapes. What changes between them is configuration (`runtime.type`, backend
selection, bootstrap entry point) — the gear code is identical.

| Shape           | Where gears run                            | How they talk                                                                                                  |
|-----------------|--------------------------------------------|----------------------------------------------------------------------------------------------------------------|
| **Single-node** | one process (edge, on-prem, dev)           | in-process via `ClientHub`                                                                                     |
| **Multi-node**  | across processes/machines, no orchestrator | REST between gears, found through the directory (gRPC to the directory itself); the caller's bearer, re-validated by each process |
| **Kubernetes**  | containerized services                     | the same, with cluster DNS discovery and the built-in or an external gateway                                  |

The transport and auth plane of each scenario are listed in one table,
[Transport per Scenario](https://github.com/constructorfabric/gears-rust/blob/main/docs/arch/toolkit-oop/DESIGN.md#311-transport-per-scenario).
Across processes a request carries one of two credentials: the tenant's bearer, which every process re-validates, or a
platform credential for infrastructure calls that act for no tenant. The `SecurityContext` itself never crosses a
process.

## Why one codebase can do this

The [SDK facade + backend pattern](../sdk-and-clienthub/) means a consumer resolves a trait and calls it without knowing
whether the implementation is an in-process adapter or a remote client (REST by default, gRPC opt-in). Because that choice is configuration, the same
logical composition of gears carries from a laptop to a cluster. This underpins the local-first workflow: compose and
test gears together in one process, then deploy the same building blocks distributed.

## Status

Single-node and multi-node (out-of-process gears over REST) are implemented. The coordination primitives a
multi-instance deployment relies on (distributed cache, leader election, distributed locks) come from the Cluster
gear; see [the cluster plane](../runtime-and-lifecycle/#the-cluster-plane) and
[Status and roadmap](../../capabilities/status-and-roadmap/).

## See also

- [Deploy Gears](../../build-with-gears/deploy/) — the how-to for each shape.
- [Run a gear out-of-process](../../build-with-gears/out-of-process/) — the multi-node path.
- [Configure a Gears application](../../build-with-gears/configure/) — the config knobs.
