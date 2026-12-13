---
title: Deploy Gears
description: Run the same gear code as a single node, across processes over REST, or as containers on Kubernetes — selected by configuration.
sidebar:
  label: Deploy Gears
  order: 14
---

The same gear code compiles into three deployment shapes. You choose with configuration, not by rewriting code. For the conceptual model, see [Deployment shapes](../../concepts/deployment-shapes/).

## Single-node

Every gear runs in one process (edge, on-prem, development). Gears talk in-process through `ClientHub`. This is what the quickstart runs — see [Install and run](../).

```yaml
gears:
  my-gear:
    runtime:
      type: local
```

## Multi-node

Gears split across processes or machines, without container orchestration. Each out-of-process gear serves its own HTTP API and registers it with the directory (service-discovery, reached over gRPC through grpc-hub). Consumers get a REST client behind the same SDK trait; gRPC is an opt-in projection. A host process spawns the gears its config marks `runtime.type: oop`, or an operator starts them against the directory of a running host such as Flight Control.

```yaml
gears:
  my-gear:
    runtime:
      type: oop
```

`config/oop-flight-control.yaml` runs the directory and the edge; `config/oop-hello.yaml` runs one gear against it. See [Run a gear out-of-process](../out-of-process/).

## Kubernetes

Gears run as containerized services with cluster-native discovery. Each service is an out-of-process gear plus the core gears it depends on. The Cluster core gear supplies coordination contracts for leader election, distributed locks and distributed cache through configured backends — see [Runtime and lifecycle](../../concepts/runtime-and-lifecycle/#the-cluster-plane).

## Build considerations

- **FIPS** — build with `--features fips` to route TLS through a validated crypto provider on Linux/macOS/Windows. See [Compliance and FIPS](../../concepts/compliance-and-fips/).
- **Configuration** — deployment differences are expressed in config and environment overrides. See [Configure a Gears application](../configure/).

## See also

- [Deployment shapes](../../concepts/deployment-shapes/) — the model in depth.
- [Runtime and lifecycle](../../concepts/runtime-and-lifecycle/) — startup and shutdown.
