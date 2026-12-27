---
order: 3
---

# 第一个 Actor

将下面的代码保存为 `hello.wings`。每条 `inc` 请求更新同一个 Actor 的状态，并返回新值。

```wings
actor Counter {
  state count = 0

  on inc(by: int) -> int {
    count += by
    count
  }
}
```

## 代码说明

- `actor Counter` 定义一个状态与行为隔离的并发单元。运行时保证同一时刻至多只有一个 worker 执行该 Actor，因此修改 `count` 不需要加锁。
- `state count = 0` 声明归属于该 Actor 的状态变量。类型（`int`）由初始值 `0` 推导，并在该实例的整个生命周期内跨消息保留。
- `on inc(by: int) -> int` 声明消息处理器。代码块末尾不带 `;` 的表达式（`count`）会作为本次回复返回。

## 一键运行

使用[安装步骤](install.md)中的工具链。`wings run` 会自动完成检查、编译并拉起配套的 `wings-runtime`：

```sh
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"inc","args":[4]}' | wings run hello.wings
```

## 分步编译与运行

如果想分别查看检查、原生编译和运行产物，可以手动分步执行。输出目录必须尚不存在。

```sh
wings check hello.wings
wings build hello.wings -o hello-native
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"inc","args":[4]}' | wings-runtime run --trusted hello-native
```

## 读取结果

```json
{"reply":3}
{"reply":7}
```

两条请求在同一进程内顺序执行，因此第二条 `inc(4)` 会看到 `count == 3` 并返回 `7`。重新启动时计数从零开始。`--trusted` 只用于可信代码构建的原生产物。

## 扩展更多处理器

可以继续添加只读查询和无返回值的重置处理器。需要通过 `wings-runtime serve` 对 HTTP 或 TCP 暴露时，加上 `pub on`：

```wings
actor Counter {
  state count = 0

  pub on inc(by: int) -> int {
    count += by
    count
  }

  pub on get() -> int => count

  pub on reset {
    count = 0;
  }
}
```

- `=> 表达式` 是单表达式处理器体的简写。
- 不写 `-> T` 的处理器返回 `()`（单向消息），末尾语句需要以 `;` 结尾。

## 下一步

- 阅读[基本语法](../language/syntax.md)了解常用表达式与类型。
- 阅读[创建多文件工程](project.md)学习模块组织与编写测试。
- 阅读[启动 HTTP 服务](http.md)将 Actor 暴露为本地 HTTP 接口。
