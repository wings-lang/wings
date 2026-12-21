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

## 编译与运行

使用[安装步骤](install.md)中的工具链。输出目录必须尚不存在。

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

两条请求在同一进程内执行，重新启动时计数从零开始。`--trusted` 只用于可信代码构建的原生产物。
