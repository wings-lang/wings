---
order: 2
---

# Build and bundle

Use `build` for one actor and `build-app` for multiple reachable actors. Start with a new output directory for each build.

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
