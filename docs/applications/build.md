---
order: 2
---

# Build and bundle

Use `build-exe` to deploy one executable. To run with a separate `wings-runtime`, use `build` for one actor or `build-app` for an application bundle. The output file or directory must not already exist.

The input defaults to the working directory. Without `-o`, `build`, `build-app` and `build-exe` write `target/actor`, `target/app` and `target/service` respectively under the working directory. For repeated development runs, `wings run` builds a temporary bundle and starts the matching `wings-runtime` next to `wings`. Pass service options after `--`. Only run trusted source.

## Standalone executable

From the repository root, build the compiler and matching runtime archive once. This requires the [source build prerequisites](../getting-started/install.md) and a host C compiler and linker.

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins --example wings_runtime
target/release/wings build-exe examples/counter.wings -o target/counter
./target/counter < examples/counter.messages.jsonl
```

The input can be a `.wings` source file, `wings.json`, or a project directory. Package builds require the declared entry and use its `start` actor. Use `--frozen` with [vendored packages](../language/modules.md). An explicitly selected, trusted static runtime can pass its own asynchronous drivers to `wings_runtime::execute`; set `WINGS_RUNTIME_LIB` to its archive for `build-exe`. Package downloads never compile native code. Rebuild existing artifacts for manifest format 9 and bundle format 10. For example, build and serve the session example:

```sh
target/release/wings build-exe examples/session-service.wings --listen http -o target/session-server
./target/session-server --http 127.0.0.1:8080
```

The executable reads JSON Lines from stdin by default. Choose `--listen http` or `--listen tcp` at build time to also support the matching [service option](serve.md) at startup. An omitted listener cannot be enabled later. A standalone program runs only its embedded application: omit `serve`, `--trusted` and the bundle path. The general-purpose `wings-runtime serve` still supports both listeners.

The linker selects outbound TCP (`io.tcp`), inbound TCP (`io.tcp.listen`), local store (`io.store`), clock, randomness (`rand.bytes`), read-only configuration (`config.get`), and process ports from the actual calls of retained actors across packages. Unreachable actors contribute no driver. Listening via `--listen` does not require or grant `io.tcp` or `io.tcp.listen`. Linking is not authorization: grant capabilities explicitly at startup, for example `--host-io io.tcp,clock.now_ms,rand.bytes --tcp-allow public-only --store-dir DIR --config-env APP_MODE`. Custom archives must implement the matching `wings_start_linked` and selected `wings_link_*` entry points.

Deploy just the executable. `build-exe` links the compiled actor object (`program.o`) directly into the executable with the host linker alongside a read-only entry table, so startup needs no temporary extraction, no LLVM, no separate runtime, and no anonymous executable mappings (`RW -> RX`). Builds target the host (macOS AArch64, Linux x86-64 with glibc, or Linux AArch64 with glibc) and still depend on compatible system libraries. Rebuild on each target platform.

At build time, `CC` selects the C compiler executable (default `cc`). The compiler looks for `libwings_runtime.a` beside `wings` and then in its `examples/` subdirectory. Set `WINGS_RUNTIME_LIB` to use a matching archive at another path.

## Explain a build

`wings build-app --explain` and `wings build-exe --explain` print the entry, exported actors, retained and trimmed actors with retention paths, each retained actor's synchronous and asynchronous capabilities, the configured RPC whitelist and HTTP route, and (for `build-exe`) the linked drivers. The explanation uses the same reachability and driver-selection logic as the artifact, so a cache hit prints the same result without re-running lowering. `--explain` does not change the artifact. Trimming follows reachability from the entry and exported actors; there is no manual `--trim`. For example, an asynchronous `io.tcp` requirement selects the outbound driver; it does not enable TCP listening or grant runtime authorization.

## Incremental build cache

`build`, `build-app`, `build-exe`, `wings run` and `wings test` reuse a cached artifact when the resolved sources, build action and options, compiler fingerprint and (for `build-exe`) runtime archive match a previous build. Entries live under `$WINGS_CACHE_DIR/builds` (default `$XDG_CACHE_HOME/wings/builds` or `~/.cache/wings/builds`). A cache hit copies the artifact to the requested output, which must still not exist; cache read or write failures fall back to a normal build. `--frozen` bypasses the build cache. Delete the cache directory to reclaim space or force fresh compilation.

## Binary size and performance optimization

Release binaries use thin LTO, one codegen unit and stripped symbols (`[profile.release]` in the workspace manifest). `build-exe` links the runtime archive and application object directly in the final host link step. The release compiler also strips local symbols on macOS and the regular symbol table on Linux by default; set `WINGS_KEEP_SYMBOLS=1` during `build-exe` to preserve native symbols for `perf` or `lldb`, or use a debug compiler and runtime archive for full native debugging. File size depends on the application and does not measure resident memory.

For profile-guided optimization, `scripts/build_pgo.py` automates the full pipeline on one host: it builds instrumented binaries with `-Cprofile-generate`, trains them on representative runtime workloads (message passing, allocation and GC churn, timers, ask/reply traffic, HTTP ingress, and outbound TCP via `io.tcp`), merges the profiles with the rustup `llvm-tools` `llvm-profdata`, and rebuilds with `-Cprofile-use`. The result mirrors a cargo target directory in `target/pgo-dist/release` together with a PGO'd `libwings_runtime.a`, so standalone executables built beside those binaries inherit the optimization:

```sh
rustup component add llvm-tools
python3 scripts/build_pgo.py
target/pgo-dist/release/wings build-exe examples/session-service.wings --listen http -o target/session-server
```

PGO only optimizes the native runtime (scheduler, mailboxes, GC, ingress); actor code is compiled per artifact by LLVM at `build` time and is unaffected. Keep training traffic representative of production — the profile is only as good as its coverage.

For bare-metal or self-hosted deployments where the binary never leaves the machine class it was built on, `RUSTFLAGS="-Ctarget-cpu=native" cargo build --release ...` unlocks the host's full instruction set at the cost of portability. The distributed binaries target the platform baseline.

## Single actor

```sh
wings check examples/counter.wings
wings build examples/counter.wings -o target/counter-native
wings-runtime run --trusted target/counter-native < examples/counter.messages.jsonl
```

## Application bundle

```sh
wings build-app examples/session-service.wings -o target/session-bundle
wings-runtime serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080 --rpc boot,dispatch,status
```

Keep the generated manifest and object files together. Rebuild from source after changing the compiler, runtime or target.

[How artifacts are loaded](../internals/aot.md)
