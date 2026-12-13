---
order: 1
---

# Development environment

Start with the [source build](../getting-started/install.md). Run commands at the repository root unless noted otherwise.

## Inspect your changes

```sh
git status --short
python3 scripts/verify_incremental.py --plan
```

## Preview documentation

Use Node.js 22.23.4 or later and npm 9.6.5 or later for the Astro site.

```sh
npm --prefix site ci
npm --prefix site run dev
```

Edit Markdown in `docs/` and `docs/zh/` together. Match paths, `order` and `todo` flags. See [collaboration guidelines](../../AGENTS.md).
