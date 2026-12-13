---
order: 5
---

# 已知限制

`0.0.x` 不承诺向后兼容。更换版本时需重新编译可信源码。

## 应用边界

- Map 仅限 Actor 内部使用。元组、`protocol`、`float`、原始字符串尚未实现。
- 监督器重启实例，不恢复业务数据。默认 HTTP 健康检查不反映业务就绪状态。
- `hostcall` 在 worker 上执行，不可直接运行阻塞 I/O。

## 测量边界

短窗口 CI 不能替代独占裸金属长稳验收。系统动态装载器元数据只按整进程计量，不做租户拆分。

[容量限制](../applications/limits.md) · [评测方法](../benchmarks/method.md) · [路线图](../roadmap.md)
