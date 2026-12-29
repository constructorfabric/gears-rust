# Fuzzing Infrastructure for Gears

This directory contains fuzzing infrastructure using [cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) and [ClusterFuzzLite](https://google.github.io/clusterfuzzlite/).

## Overview

Continuous fuzzing helps discover:
- Panics and crashes
- Logic bugs in parsers and validators
- Excessive work on individual inputs

## Quick Start

### Prerequisites

```bash
# Install cargo-fuzz (requires nightly)
cargo install cargo-fuzz
```

### Running Fuzzing Locally

Run these commands from the repository root.

```bash
# Build all fuzz targets
make fuzz-build

# Smoke-test all targets
make fuzz

# Run specific target for longer
make fuzz-run FUZZ_TARGET=fuzz_odata_filter FUZZ_SECONDS=300

# List all available targets
make fuzz-list
```

### Using CI Script

```bash
# Build fuzz targets
python tools/scripts/ci.py fuzz-build

# Run smoke tests
python tools/scripts/ci.py fuzz --seconds 60

# Run specific target
python tools/scripts/ci.py fuzz-run fuzz_odata_filter --seconds 300
```

## Fuzz Targets

| Target | Priority | Component | Description | Status |
|--------|----------|-----------|-------------|--------|
| `fuzz_odata_filter` | HIGH | OData parsing | Fuzzes $filter query string parser | Implemented |
| `fuzz_odata_cursor` | HIGH | Pagination | Fuzzes cursor decoder (base64+JSON) | Implemented |
| `fuzz_odata_orderby` | MEDIUM | OData parsing | Cursor sort keys with a `+`/`-` prefix (`ODataOrderBy::from_signed_tokens`) | Implemented |
| `fuzz_http_proxy_sanitize` | HIGH | OAGW proxy | Fuzzes the request-header sanitizer | Implemented |
| `fuzz_html_parser` | MEDIUM | file_parser | Fuzzes HTML document parser | Implemented |

Which primary untrusted input each target covers, which inputs are not yet covered and why, and
the crash-triage record: [`docs/security/fuzz-coverage.md`](../../docs/security/fuzz-coverage.md).

## Continuous Fuzzing in CI

The [workflow](../../.github/workflows/clusterfuzzlite.yml) runs on matching pull
requests or manual dispatch. It attempts to upload build output on failure.
See the [coverage map](../../docs/security/fuzz-coverage.md) for crash triage.

## Reproducing Crashes

If a crash is found:

```bash
# Crashes are saved in artifacts/
cd tools/fuzz
cargo fuzz run --fuzz-dir . fuzz_odata_filter artifacts/fuzz_odata_filter/crash-*
```

## Corpus Management

```bash
# Minimize corpus (remove redundant inputs)
make fuzz-corpus FUZZ_TARGET=fuzz_odata_filter

# Add seed inputs
mkdir -p tools/fuzz/corpus/fuzz_odata_filter
echo 'name eq "test"' > tools/fuzz/corpus/fuzz_odata_filter/my_seed.txt
```

## Best Practices

1. **Don't panic on invalid input** - use `Result` types
2. **Limit resource usage** - add timeouts and size limits
3. **Add seed corpus** - good inputs speed up fuzzing
4. **Run locally before PR** - catch issues early

## Cleaning Up

```bash
# Remove all fuzzing artifacts
make fuzz-clean

# Or using CI script
python tools/scripts/ci.py fuzz-clean
```

## Resources

- [cargo-fuzz book](https://rust-fuzz.github.io/book/cargo-fuzz.html)
- [ClusterFuzzLite docs](https://google.github.io/clusterfuzzlite/)
- [libFuzzer options](https://llvm.org/docs/LibFuzzer.html#options)

## Troubleshooting

### cargo-fuzz not found

```bash
cargo install cargo-fuzz
```

### Nightly toolchain issues

```bash
rustup install nightly
# Use +nightly flag with cargo-fuzz commands:
cargo +nightly fuzz run --fuzz-dir tools/fuzz fuzz_odata_filter
```

### Linker error on macOS

If an AddressSanitizer build fails with `ld: initializer pointer has no target`,
see [inventory#90](https://github.com/dtolnay/inventory/issues/90). Run the targets on Linux in that case.

### Build failures

Make sure all dependencies are available:

```bash
cd tools/fuzz
cargo check --all
```

## Sources

- [`.github/workflows/clusterfuzzlite.yml`](../../.github/workflows/clusterfuzzlite.yml) — the PR fuzz job (build, run, crash artifacts)
- [`.clusterfuzzlite/build.sh`](../../.clusterfuzzlite/build.sh), [`.clusterfuzzlite/Dockerfile`](../../.clusterfuzzlite/Dockerfile) — what CI builds and on which base image
- [`.gears-dna/gears.mk`](../../.gears-dna/gears.mk), [`gears-rust.mk`](../../gears-rust.mk) — the `make fuzz*` targets and `FUZZ_DIR := tools/fuzz`
- [`fuzz_targets/`](fuzz_targets/) — the harnesses themselves
- [Fuzzing coverage of primary untrusted inputs](../../docs/security/fuzz-coverage.md) — which inputs each target covers, gaps and dispositions, crash triage
