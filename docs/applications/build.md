---
order: 2
---

# Build and bundle

Use `build-exe` to deploy one executable. To run with a separate `wings-vm`, use `build` for one actor or `build-app` for an application bundle. The output file or directory must not already exist.

## Standalone executable

From the repository root, build the compiler and matching runtime archive once. This requires the [source build prerequisites](../getting-started/install.md) and a host C compiler and linker.

```sh
cargo build --release --locked -p wings-compile -p wings-vm --bins --example wings_runtime
target/release/wings-compile build-exe examples/counter.wings -o target/counter
./target/counter < examples/counter.messages.jsonl
```

The input can be a `.wings` source file, `wings.json`, or a project directory. As with `build-app`, the entry actor is `Main` if present, otherwise the last actor in the bundle. For example, build and serve the multi-actor Rooms project:

```sh
target/release/wings-compile build-exe examples/rooms -o target/rooms-server
./target/rooms-server --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

The executable reads JSON Lines from stdin by default. Pass [service options](serve.md) such as `--workers`, `--tcp` or `--http` directly. It runs only the embedded application, so omit `serve`, `--trusted` and the bundle path. Only build and run trusted code.

Deploy just the executable. It loads the embedded bundle in memory without extracting files and needs neither LLVM nor a separate VM. Builds target the host (macOS AArch64 or Linux x86-64 with glibc) and still depend on compatible system libraries. Rebuild on each target platform.

At build time, `CC` selects the C compiler executable (default `cc`). The compiler looks for `libwings_runtime.a` beside `wings-compile` and then in its `examples/` subdirectory. Set `WINGS_RUNTIME_LIB` to use a matching archive at another path.

## Single actor

```sh
wings-compile check examples/counter.wings
wings-compile build examples/counter.wings -o target/counter-aot
wings-vm run --trusted target/counter-aot < examples/counter.messages.jsonl
```

## Application bundle

```sh
wings-compile build-app examples/session-service.wings -o target/session-bundle
wings-vm serve --trusted target/session-bundle --workers 2 --http 127.0.0.1:8080
```

Keep the generated manifest and object files together. Rebuild from source after changing the compiler, runtime or target.

[How artifacts are loaded](../internals/aot.md)
