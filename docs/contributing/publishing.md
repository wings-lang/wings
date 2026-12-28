---
order: 3
---

# Publishing crates

## Release Policy & Compatibility

- Source repository: <https://github.com/wings-lang/wings>, licensed under `Apache-2.0` (see [LICENSE](../../LICENSE)) and published exclusively to crates.io.
- **No Backward Compatibility in `0.x` / `0.0.x`**: Early releases may introduce breaking changes to syntax, ABI layouts, artifact manifests, and Rust APIs without deprecation shims.
- Because an unrelated third-party crate named `wings` already exists on crates.io, Wings publishes the 13 explicit workspace crates listed below rather than an umbrella `wings` or `wings-lang` package.

## Branch Protection & Manual Release Workflow

- Daily pull requests use the `incremental` CI check. Repository administrators must update protected-branch required checks from the old native/MSRV/site jobs to `incremental` when adopting this workflow; editing workflow files does not update GitHub branch protection.
- Before publishing, manually dispatch `.github/workflows/release.yml` on the exact release commit and require successful `native (macos-15, arm64)`, `native (ubuntu-24.04, x86_64)`, `msrv` (Rust `1.100.1`), and `site` jobs. Run the separate manual `benchmark.yml` when validating performance claims. Incremental cached results never replace release evidence.
- Releases are executed manually from a clean `main` checkout only when explicitly requested by a maintainer. Because crates.io versions are immutable, every crate is verified with `--dry-run` before publishing.

## Topological Publish Order

Internal dependencies specify both `path` and exact `version` constraints, requiring publication in topological DAG order via `cargo publish -p <crate> --locked --registry crates-io` (set `CARGO_REGISTRIES_CRATES_IO_INDEX=sparse+https://index.crates.io/` when a local mirror index is configured):

1. `wings-source`
2. `wings-analysis`
3. `wings-syntax`
4. `wings-stdlib`
5. `wings-sema`
6. `wings-project`
7. `wings-abi`
8. `wings-ir`
9. `wings-artifact`
10. `wings-codegen`
11. `wings-compiler`
12. `wings-lsp`
13. `wings-runtime`

[Version history](releases.md)
