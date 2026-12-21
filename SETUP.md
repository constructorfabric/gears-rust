# Development Setup

The complete copy-pasteable setup instructions for macOS, Linux, and Windows are published in the [Prepare environment guide](https://constructorfabric.github.io/gears-rust-web-docs/build-with-gears/#prepare-environment).

The source for that page is [docs/web-docs/build-with-gears/index.mdx](docs/web-docs/build-with-gears/index.mdx). After preparing the environment, continue with [Build and run](https://constructorfabric.github.io/gears-rust-web-docs/build-with-gears/).

## Git hooks

The first `make` run installs git hooks (rustfmt, link, forbidden-words and CRLF checks on commit; clippy, architecture lints, CFS, links and forbidden words on push). The hooks run only in clones where `make` ran once; `make uninstall-hooks` disables them for that clone persistently (`make install-hooks` turns them back on). Opt out with `GEARS_NO_HOOKS=1`, bypass with `--no-verify`. Details: [CONTRIBUTING.md](CONTRIBUTING.md#261-git-hooks).
