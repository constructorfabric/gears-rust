# cf-gears-toolkit-k8s-auth

Kubernetes `TokenReview`-based platform-plane authenticator for ToolKit.

Provides `K8sTokenReviewAuthenticator`, a concrete
`toolkit_security::InternalAuthenticator` that validates an inbound
`X-ToolKit-Internal-Token` (a projected `ServiceAccount` JWT) via the Kubernetes
`TokenReview` API and resolves the caller to a
`PlatformIdentity::KubernetesServiceAccount`.

Kept in its own leaf crate so foundational crates stay free of the `kube` /
`k8s-openapi` dependency. Wire it into the OoP bootstrap via
`DynInternalAuthenticator` for Profile 3 (`InternalCredential::KubeServiceAccountToken`).

## Kubernetes API version

`k8s-openapi` accepts exactly one Kubernetes API version feature per build, so
this crate enables none. The application that links it, directly or through
the `k8s-auth` feature of `cf-gears-toolkit`, `cf-gears-grpc-hub`,
`cf-gears-api-gateway` or `cf-gears-cluster`, enables one, matching the oldest
API server it runs against:

```toml
[dependencies]
k8s-openapi = { version = "0.28", features = ["latest"] } # or "v1_32", "v1_33", ...
```

Without one, the build stops in the `k8s-openapi` build script with "None of
the v1_* features are enabled".
