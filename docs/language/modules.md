---
order: 10
---

# Modules and imports

Top-level `struct`, `enum`, `actor`, `supervisor`, `fn`, `const`, and `type` items are file-private by default and exported with `pub`. Files import explicit symbols via `import "./path" { ItemA, ItemB }`. The compiler resolves imports topologically and rejects cycles (`M003`) and private/missing imports (`M004`/`M005`). `build-app` and `build-exe` bundle all reachable actors. Loading is bounded to import depth 64, 1,024 modules, and 32 MiB of total source; exceeding a budget reports `M009` at the importing file and span (or at the entry file for an oversized entry).

```wings
import "./types.wings" { SessionCommand, SessionStatus }
import "./worker.wings" { SessionWorker }
```

## Local dependencies

Run `wings-compile check .` or `wings-compile build-app . -o app` at the root. `check`, `build`, `build-app`, and `build-exe` accept a project directory, `wings.json`, or a source file. A source file remains the entry and uses the nearest ancestor manifest for aliases. Manifest paths are relative to the manifest and must end in `.wings`. The optional `dependencies` table maps names to local files only. Ordinary imports resolve from the importing file, with an optional `.wings` suffix. No registry, downloads, or version resolution are involved.

[Create a project](../getting-started/project.md)

## Editor support

`wings-lsp` follows imports from the configured entry and from open files outside its graph. Without a manifest, open files are the roots. Open text overrides disk until close. Saving or receiving a client file-change notification refreshes disk dependencies. Hover, definition, references, diagnostics, and rename cover these graphs, including explicit import sites. Completion respects visibility; document symbols stay local. The server does not scan unrelated files for callers.

`wings-lsp` checks the affected module graphs before and after renaming. It rejects edits if a graph has errors or a reference would resolve to a different declaration. Renaming a value used in field shorthand expands it to `field: new_name`.
