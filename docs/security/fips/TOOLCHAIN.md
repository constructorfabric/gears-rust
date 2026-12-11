# FIPS Toolchain

Any environment that builds `aws-lc-fips-sys` (local development, Docker,
CI) must have the following tools installed in addition to the Rust toolchain.
The versions below are derived from the AWS-LC FIPS 4.x branch
[`fips-2025-09-12-lts`](https://github.com/aws/aws-lc/tree/fips-2025-09-12-lts), which `aws-lc-fips-sys` 0.14.x
builds (AWS-LC FIPS 4.2.0 today; see [SECURITY.md](../SECURITY.md#linux-module-version)).

| Tool | Minimum version | Recommended | Notes |
|------|-----------------|-------------|-------|
| **Go** | ≥ 1.17.13 | **1.21.x** | Builds AWS-LC integrity-test tooling; not used for application code. |
| **CMake** | 3.5 | latest | BUILDING.md says 3.0, but the branch's `CMakeLists.txt` requires 3.5 (`cmake_minimum_required(VERSION 3.5..3.31)`). |
| **Perl** | recent | latest | AWS-LC code-generation scripts. |
| **C/C++ compiler** | C++11 (GCC 4.1.3+ / Clang) | — | System default is typically sufficient. Clang 20 or newer needs `aws-lc-fips-sys` 0.14.2 or newer ([aws/aws-lc-rs#1202](https://github.com/aws/aws-lc-rs/issues/1202)). |

## Go version policy

Go is a hard build-time dependency of `aws-lc-fips-sys`, required to compile
AWS-LC's FIPS integrity-test tooling. It is **not** used for application code.

We standardize on **Go 1.21.x** across all build environments:

- **CI** - `actions/setup-go` pinned to `go-version: '1.21.x'`.
- **Docker** - base images should install Go 1.21.x.
- **Local dev** - any Go ≥ 1.21 works; avoid the bleeding-edge `stable`
  release to stay consistent with CI.

**When to bump**: only when AWS-LC upstream raises its minimum Go version or
a security fix in Go itself is relevant to the FIPS build tooling. Recheck this
page when `aws-lc-fips-sys` moves to another FIPS branch: mainline AWS-LC, the
base of the next FIPS branch, already requires Go 1.20.

## References

- [AWS-LC BUILDING.md (FIPS 4.x branch)](https://github.com/aws/aws-lc/blob/fips-2025-09-12-lts/BUILDING.md) - Go 1.17.13+
- [AWS-LC BUILDING.md (mainline)](https://github.com/aws/aws-lc/blob/main/BUILDING.md) - Go 1.20+
- [aws-lc-fips-sys README](https://github.com/aws/aws-lc-rs/blob/main/aws-lc-fips-sys/README.md)
- CI workflows: `.github/workflows/ci.yml`, `.github/workflows/api_contracts.yml`
