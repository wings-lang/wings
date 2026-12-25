---
order: 11
---

# Modules and imports

Top-level `struct`, `enum`, `actor`, `supervisor`, `fn`, `const`, and `type` items are file-private by default and exported with `pub`. Files import explicit symbols via `import "./path" { ItemA, ItemB }`. The compiler resolves imports topologically and rejects cycles (`M003`) and private/missing imports (`M004`/`M005`). `build-app` and `build-exe` bundle all reachable actors. Loading is bounded to import depth 64, 1,024 modules, and 32 MiB of total source; exceeding a budget reports `M009` at the importing file and span (or at the entry file for an oversized entry).

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## Names and re-exports

```wings
import "@cache" { Client as CacheClient }
import "@search" { Client as SearchClient }
pub import "./model" { Row as SearchRow }
```

Each file has its own top-level names. Different libraries may each declare a private `Helper` or a public `Client`. Within a file, duplicate imports (`M006`) and conflicts with local declarations (`M007`) are errors. Use `as` to give a binding a different name. The original spelling is not bound by that import.

An ordinary import stays private. `pub import` also exports the local name, here `SearchRow`. It cannot expose a private declaration from another file. Multiple aliases for one declaration share a type. Two separately declared types remain distinct even if their fields match.

## Local dependencies

`wings check` accepts a directory, `wings.json` or a source file. A source file remains the entry and uses the nearest manifest for aliases. Each package declares `name`, `kind` (`app` or `lib`), `wings` (exact compiler version) and `entry` (a relative `.wings` file). Apps also specify `start`, a parameterless actor declared in the entry file. Libraries omit `start`. Optional `version` is the package’s own semantic version. It does not affect resolution or replace commit and digest pins.

From the consuming package root, `wings add math ../arithmetic` adds `"dependencies": {"math": {"path": "../arithmetic"}}`. Only library directories are accepted. `import "@math" { twice }` resolves through the importing package's direct dependencies to the library entry. Ordinary imports are relative to the importing file, may omit `.wings`, and must stay inside the same package. The compiler and editor validate the local graph before loading modules, with limits of 128 packages, 512 edges and depth 32. Cycles are rejected.

The library entry must export the named types used in its public function signatures, fields, enum payloads, actor constructors and public messages (`M012`). Re-export them under any suitable name. Types used only in actor state or local variables can stay private. Use `wings check --capabilities` on a library package to list the host capabilities its actors derive without building an application.

## Pin and vendor dependencies

A library may declare named entries with `"exports": {"protocol": "src/protocol.wings"}`. Import `@http/protocol` to load that public API independently of `@http`. Other subpaths are private. Each selected entry must export the types used in its public signatures.

For an app with `start`, `build-app` and `build-exe` retain the start actor, public actor exports, typed PID reply targets, spawned actors, message targets and supervised children transitively. Type checks run before pruning. Unused actors do not contribute host requirements. Loose source files without an explicit start retain all actors.

Only `wings fetch` downloads packages. Set `URL` to `https://github.com/OWNER/REPO/archive/COMMIT.tar.gz`, replacing `COMMIT` with all 40 hexadecimal digits. The package must be a library with `wings.json` at the repository root. Fetch uses `curl` and its proxy environment to contact the matching HTTPS `codeload.github.com` endpoint directly, without following redirects. It does not run package scripts.

```sh
wings fetch . --add math "$URL"
wings fetch .
wings fetch . --vendor
wings check . --frozen
wings build-exe . --frozen -o service
```

For an existing alias, including a `path` dependency, use `wings fetch . --update math "$URL"` instead of `--add`. Both commands accept new bytes explicitly. Capability changes are derived by scanning every `.wings` source in the old and new dependency packages for `hostcall`, `hostcall_async` and `native_async`, and each change names the package it comes from. If the previous version is unavailable, the command says comparison is impossible and lists the current requirements. Review the reported dependency and capability changes before committing `wings.json`. Each pin stores `url` and `hash` (`sha256:` plus 64 lowercase hexadecimal digits over the compressed bytes). A first download does not establish trust. Plain `fetch` restores missing pins, never changes them. Remote libraries may depend only on pinned archives.

Resolution checks `vendor/sha256/<digest>.tar.gz` first, then `$WINGS_CACHE_DIR/packages/sha256` (default: `$XDG_CACHE_HOME/wings` or `~/.cache/wings` for `WINGS_CACHE_DIR`). A corrupt file is an error, not a cache miss. Commit `vendor/sha256` with the root sources and manifest for offline CI. `--vendor` and `--frozen` reject all `path` dependencies. Frozen checks, runs and all three builds ignore the global cache. Runtime binaries do not use the package graph.

For an unpublished library the root manifest can use `{"vendor":"sha256:<digest>"}` instead of `url` and `hash`. Supply a tar.gz with a single top-level directory and `wings.json` inside it. This pin always requires the matching project archive, even during `fetch`; it never downloads or reads the global cache.

Archives have one enclosing directory, regular files and directories only. Limits are 8 MiB compressed, 32 MiB expanded and 4,096 entries per archive; the graph allows 64 MiB compressed and 128 MiB expanded after digest deduplication. The loader reads verified bytes directly. The LSP returns read-only `wings-pkg:` locations; clients can request `wings/packageSource` with `{ "uri": "..." }` for the text. Use an explicit local alias to rename an import.

## Use the registry

From a new project beside the source checkout, run `wings add standard ../wings/examples/standard` (adjust the relative path). `wings api ../wings/examples/standard` lists public signatures, re-exports and host capabilities. The registry itself needs no host grant.

```wings
import "@standard" { Registry, new_registry, registry_len }

actor Main {
  state rooms: Registry<int, int> = new_registry::<int, int>(32)
  pub on count -> int => registry_len(rooms)
}
```

`registry_register` enforces one key per value. Duplicate keys yield `Existing`, duplicate values under another key yield `ValueTaken`, and capacity exhaustion yields `Full`. These outcomes preserve the table. Commit the new table only on `Inserted`. A stale `down` cannot remove the replacement PID. The entry routes shards; `shard_for_int` only computes an index. See the [room directory](../../examples/typed-registry.wings). Queries infer type arguments from a known `Registry<K, V>`; use `::<K, V>` after the function name when inference is ambiguous. Local paths are for development. Frozen builds require a pinned archive as described above.

`registry_can_insert` checks directory capacity, not scheduler slots. A failed `spawn` can terminate the actor that attempted it. If the directory must survive, ask a separate factory to create the room and register only a successful reply. The [four-slot example](../../examples/registry-spawn-failure.wings) runs with `serve --actors 4`: the directory checks both indexes after the factory fails, waits for a spare actor to exit, then retries.

## Using independent libraries

The [snapshot example](https://github.com/wings-lang/wings-examples/blob/main/examples/packages/src/main.wings) imports libraries from separate repositories. Its [manifest](https://github.com/wings-lang/wings-examples/blob/main/examples/packages/wings.json) pins each archive by commit and digest. From the [wings-examples](https://github.com/wings-lang/wings-examples) checkout, run `wings check examples/packages --frozen` to check the project without a network connection, global cache or sibling checkouts.

- [wings-url](https://github.com/wings-lang/wings-url) splits the request target. [wings-web](https://github.com/wings-lang/wings-web) builds a JSON envelope, not HTTP headers or a transport status.
- [wings-metrics](https://github.com/wings-lang/wings-metrics) summarizes counters. [wings-json](https://github.com/wings-lang/wings-json) reads the timestamp, [wings-time](https://github.com/wings-lang/wings-time) converts it to UTC and [wings-log](https://github.com/wings-lang/wings-log) formats a log line. The caller supplies the snapshot and controls output.
- The [Agent example](../examples/agent.md) uses [wings-http](https://github.com/wings-lang/wings-http) for HTTP framing and [wings-journal](https://github.com/wings-lang/wings-journal) for conditional append payloads and replay validation. The calling actor holds the host grants.

[Create a project](../getting-started/project.md)

## Editor support

`wings-lsp` follows imports from the configured entry and from open files outside its graph. Without a manifest, open files are the roots. Open text overrides disk until close. Saving or receiving a client file-change notification refreshes disk dependencies. Hover, definition, references, diagnostics, rename, formatting, W002 quick fixes, signature help for direct function calls, type inlay hints for inferred locals, and semantic tokens cover these graphs, including explicit import sites. Completion respects visibility; document symbols stay local. The server does not scan unrelated files for callers.

Save all changed files before comparing diagnostics with `wings check` at the project root. An unsaved library edit can change a caller's diagnostics even through a re-export. Actor-local handles (`req`, `timer`, `mon`) cannot be message parameters; check the highlighted type in the receiving handler.

`wings-lsp` checks the affected module graphs before and after renaming. It rejects edits if a graph has errors or a reference would resolve to a different declaration. Renaming a value used in field shorthand expands it to `field: new_name`.
