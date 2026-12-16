---
order: 11
---

# Modules and imports

Top-level `struct`, `enum`, `actor`, `supervisor`, `fn`, `const`, and `type` items are file-private by default and exported with `pub`. Files import explicit symbols via `import "./path" { ItemA, ItemB }`. The compiler resolves imports topologically and rejects cycles (`M003`) and private/missing imports (`M004`/`M005`). `build-app` and `build-exe` bundle all reachable actors. Loading is bounded to import depth 64, 1,024 modules, and 32 MiB of total source; exceeding a budget reports `M009` at the importing file and span (or at the entry file for an oversized entry).

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## Local dependencies

`wings check` accepts a directory, `wings.json` or a source file. A source file remains the entry and uses the nearest manifest for aliases. Each package declares `name`, `kind` (`app` or `lib`), `wings` (exact compiler version) and `entry` (a relative `.wings` file). Apps also specify `start`, a parameterless actor declared in the entry file. Libraries omit `start`.

From the consuming package root, `wings add math ../arithmetic` adds `"dependencies": {"math": {"path": "../arithmetic"}}`. Only library directories are accepted. `import "@math" { twice }` resolves through the importing package's direct dependencies to the library entry. Ordinary imports are relative to the importing file, may omit `.wings`, and must stay inside the same package. The compiler and editor validate the local graph before loading modules, with limits of 128 packages, 512 edges and depth 32. Cycles are rejected.

Replace old file aliases with relative imports or move the file into a library package. Top-level names must still be unique across the compiled modules, including private declarations (`M008`). **TODO:** per-module declaration identities, re-exports and remote dependencies.

[Create a project](../getting-started/project.md)

## Editor support

`wings-lsp` follows imports from the configured entry and from open files outside its graph. Without a manifest, open files are the roots. Open text overrides disk until close. Saving or receiving a client file-change notification refreshes disk dependencies. Hover, definition, references, diagnostics, and rename cover these graphs, including explicit import sites. Completion respects visibility; document symbols stay local. The server does not scan unrelated files for callers.

`wings-lsp` checks the affected module graphs before and after renaming. It rejects edits if a graph has errors or a reference would resolve to a different declaration. Renaming a value used in field shorthand expands it to `field: new_name`.
