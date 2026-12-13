---
order: 1
---

# 开发环境

先[构建源码版](../getting-started/install.md)。除非特别说明，命令均在仓库根目录运行。

## 检查改动范围

```sh
git status --short
python3 scripts/verify_incremental.py --plan
```

## 预览文档

构建 Astro 网站需要 Node.js 22.23.4 及以上版本和 npm 9.6.5 及以上版本。

```sh
npm --prefix site ci
npm --prefix site run dev
```

同步编辑 `docs/` 与 `docs/zh/` 下的 Markdown，保持路径、`order` 和 `todo` 标记一致。参见[协作约定](../../../AGENTS.md)。
