---
order: 1
---

# What is Wings?

Wings is a statically typed, natively compiled programming language for highly concurrent, stateful applications. Each actor owns its state and handles one message at a time. For example, a [room](../examples/rooms.md) can update its member list while other rooms handle their own messages independently.

The `wings` compiler checks message types and generates native machine code with LLVM. Wings Runtime schedules actors, collects garbage per actor, enforces resource quotas, and restarts failed actors according to their supervision policy. You can [deploy](../applications/build.md) a single executable with the runtime built in or load an application bundle with `wings-runtime`.

The project is currently in its `0.0.x` early evolution phase, prioritizing execution-model soundness, runtime efficiency, and code simplicity **without promising backward compatibility for syntax, ABI, artifact manifests, or host APIs**.

## Target Workloads & Non-Goals

Wings targets services that run trusted application code:

1. **IM / IoT Session Gateways & Routing**: Hundreds of thousands of small-state, low-duty-cycle persistent sessions managed as isolated state-machine actors.
2. **AI Agent Session & Workflow Orchestration**: Long-lived conversational state, asynchronous sub-task fan-out (`spawn` / `ask`), periodic heartbeats (`send_after`), and crash recovery (`monitor`).
3. **Soft-Realtime Rooms & Coordination Shards**: Game rooms, collaborative state shards, or matching coordinators requiring single-actor fault containment without stalling peer actors on shared worker threads.

Explicit non-goals:
- Hard real-time control systems (microsecond deterministic deadlines are not guaranteed).
- Hostile multi-tenant security sandboxing (`--trusted` loads locally trusted build artifacts only; untrusted extensions belong in separate OS subprocesses).
- Running arbitrary third-party Rust crates directly on managed coroutine stacks, or replicating the full Erlang/OTP standard library and distributed clustering protocol.

## Baseline Comparison

High-density stateful session workloads require both lightweight per-session fault isolation and tight control over scheduling tail latency and memory slope:

| Approach | Execution Model | Fault & Resource Boundary | Primary Trade-off |
|---|---|---|---|
| Native Rust Actors (Tokio / kameo) | Native machine code | Partial panic catching; no automatic CPU preemption or per-actor memory quotas | High raw throughput ceiling, but infinite loops, memory fairness, and state isolation rely entirely on developer discipline |
| WASM Actors (Wasmtime) | JIT / AOT sandbox | Strong linear-memory & trap isolation for untrusted code | Per-instance linear memory, tables, and host-bridge overhead are heavy for millions of tiny stateful sessions |
| BEAM (Erlang / Elixir) | JIT bytecode VM | Battle-tested process heap isolation, preemptive scheduling, and OTP supervision | Dynamic tagging, message copying, and dispatch overhead leave room for improvement in compute-mixed and dense session workloads |
| **Wings** | Native code with an actor runtime | Isolated actor state, compiler-inserted safepoints, and runtime, tenant, and process quotas | Native modules target a specific platform and must come from a trusted build. |

BEAM serves as the primary throughput and memory baseline; native Tokio implementations establish hardware lower bounds, while Wasmtime contrasts an alternative managed runtime boundary.

## Success Criteria

- Under identical workloads on the same macOS AArch64 and Linux x86-64 hosts, achieve **both higher sustained throughput and lower whole-machine memory usage** than BEAM while meeting the same p99 / p999 tail-latency and zero-starvation constraints.
- Report idle, mixed-active, and hot-queue workloads separately without cherry-picking partial metrics across incompatible configurations or disabling mandatory safepoints and resource admission.

## Suggested Learning Path

1. **[Install Wings](install.md)** and run **[Your first actor](first-actor.md)** to see isolated state and JSON-Lines messaging in action.
2. Walk through **[Basic syntax](../language/syntax.md)**, **[Variables and state](../language/state.md)**, and **[Actors and PIDs](../actors/pid.md)** to learn how actors communicate without shared mutable memory.
3. Follow **[Create a project](project.md)** and **[Start an HTTP service](http.md)** to build multi-file apps, write tests, and serve HTTP RPC.
4. Explore end-to-end applications such as **[Wings Rooms](../examples/rooms.md)**, **[AI agent sessions](../examples/agent.md)**, and **[Server-side rendering](../applications/ssr.md)**.
