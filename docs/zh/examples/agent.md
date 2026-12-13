---
order: 6
todo: true
---

# AI Agent 会话编排

> TODO：外部 I/O 目标版本为 `0.0.7`。目前尚无可运行的 Agent 集成。

## 验收场景

同时提交两条提示，按相反顺序返回 HTTP 结果并通过 ID 关联。取消其中一个请求，忽略迟到回复，验证另一会话仍能继续工作。

[当前宿主能力](../applications/hostcall.md)
