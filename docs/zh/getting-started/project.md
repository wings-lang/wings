---
order: 4
---

# 创建多文件工程

将同版本的 `wings` 和 `wings-runtime` [安装](install.md)在同一目录。基础应用和库模板内嵌在 `wings` 中，初始化不需要联网。目标目录必须为空或尚不存在。`wings init .` 使用当前目录。

## 创建应用和库

```sh
wings init arithmetic --lib
wings check arithmetic
wings init service
cd service
wings add math ../arithmetic
```

库从 `src/lib.wings` 导出 `twice`。`add` 将库目录以别名 `math` 写入应用的 `wings.json`。自动填写的编译器版本必须与 `wings --version` 一致。`wings init --lib` 默认将库自身的 `version` 设置为 `0.0.1`。

## 调用库函数

将 `service/src/main.wings` 中的计数器替换为：

```wings
import "@math" { twice }
actor Main { pub on calculate(value: int) -> int => twice(value) }
```

在 `service/` 中检查应用并发送消息：

```sh
wings check
echo '{"message":"calculate","args":[21]}' | wings run -- --rpc calculate
```

预期回复 `{"reply":42}`。库可单独检查，运行时需要应用入口。依赖规则见[模块与导入](../language/modules.md)。

## 测试、格式化与查询 API

在文件顶层编写测试，可以与被测函数或 Actor 放在一起：

```wings
test "a positive total" {
  let items = [-1, 2, 3]
  items.filter(|item| item > 0).sum() == 5
}
```

`wings test [input] [--frozen] [--affected] [--filter <名称>] [--seed <n>] [--replay <文件>]` 先检查入口，再按路径顺序发现本包的测试，包括未导入的 `.wings` 文件。每个文件最多 64 个测试，文件内名称唯一。`--filter` 精确匹配名称，同名跨文件测试都会运行；`--affected` 按本地导入反向依赖仅选择受变更影响的测试文件（遇到清单、删除、重命名或宿主替身覆盖时保守回退为全量运行）。`--seed <n>` 为 `test_seed()` 或 `pub on run(seed: int) -> bool` 提供确定性输入；失败用例会自动保存重放记录与虚拟时间轨迹，可用 `wings test --replay <文件>` 重放校验。指定源文件只运行该文件。依赖包、嵌套包、符号链接、`.git`、`target` 和 `vendor` 不参与目录扫描。没有匹配项或任一测试失败时返回非零。

每例使用独立的运行时进程，无宿主授权，限制为 500 万步和 15 秒。测试末尾可以写布尔表达式，或用 `assert_eq(actual, expected)` 比较 `int`、`float`、`bool` 和 `str`。两侧各计算一次，失败时报告文件、行列、期望值和实际值。普通构建不包含测试处理器。

用 `run_actor(Scenario)` 作为测试的唯一表达式，运行同文件无参 Actor 的 `pub on run -> bool`。空闲时虚拟时钟推进到下一次定时器或请求截止时间。

`wings test examples/test-async-host.wings --mock-host ScriptedHost` 替换测试文件及其导入模块中的 `hostcall_async` 和 `native_async`。在测试文件中声明无参替身 Actor，实现 `pub on request(name: str, payload: bytes) -> bytes`。编译器先检查原始调用，每次调用再交给新建的替身实例。原生调用传入 `native.<库名>` 和编码后的方法名、参数。原超时、回调上下文和取消仍然生效。替身自身不能发起异步宿主调用；同步调用不替换。

延迟回复可测试超时，在替身中使用 `fail` 可模拟**受理后**失败。运行 `wings test examples/test-host-rejection.wings --reject-host io.test` 模拟**受理前**拒绝：提交方处理器在参数求值后于调用点失败，不创建请求，也不产生回调。调用方可观察到 `Reply::Failed`。该选项精确匹配异步能力名，包括 `native.<库名>`，对匹配的能力优先于 `--mock-host`，不会启动真实驱动。若需在单个用例内跨请求复用有状态服务替身且不授予宿主权限，可用 `service` 契约配合参数化 `spawn` 注入 `impl` Actor（见[服务替身测试](../../../examples/test-service-double.wings)和[Actor 与 PID](../actors/pid.md)）。另见[异步测试](../../../examples/test-async-host.wings)和[标准库测试](../../../examples/stdlib-tests.wings)。

`wings fmt [input]` 在相同扫描范围内就地格式化源文件，保留注释、字面量和语句换行。`wings fmt --check [input]` 只检查格式，不写文件。`wings api` 输出 Markdown 参考，签名来自编译器和编辑器使用的同一份内置注册表；`wings api <应用> [--frozen] --format json` 从应用公开的 RPC 放行表和 HTTP 路由导出语言无关的 JSON 契约。`wings check --deny-warnings` 保持普通检查的输出，但存在告警时返回非零退出码；`wings explain <编号>`（`W001`–`W005`）输出各告警的触发条件与修正方法。`wings check --capabilities` 输出推导出的宿主能力，`wings check --effects` 按处理器输出副作用与错误路径摘要。

## 启动 HTTP API

API 模板由 [wings-web](https://github.com/wings-lang/wings-web) 提供。在工作目录中克隆一次即可。已有本地副本时，跳过克隆，将 `--template` 指向其中的 `templates/api` 目录。初始化可离线完成，不会添加包依赖。

```sh
git clone https://github.com/wings-lang/wings-web.git
wings init api --template ./wings-web/templates/api
wings run api -- --rpc add --http 127.0.0.1:8080
```

模板路径须为绝对路径或以 `./`、`../` 开头。只读取 `main.wings` 和 `README.md` 两个 UTF-8 普通文件，每个最多 64 KiB，不执行模板脚本。

另开终端执行 `curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add`，处理器返回 `42`。部署步骤见[构建与应用打包](../applications/build.md)。
