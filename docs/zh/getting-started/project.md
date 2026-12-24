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

`wings test [input] [--frozen]` 编译指定文件或包入口里的测试，最多 64 个，名称不能重复。导入规则不变，不执行依赖的测试。测试体必须返回 `bool`，只有 `true` 表示通过。每例使用独立的运行时进程，没有宿主授权，上限为 500 万步和 15 秒。每例运行在测试模式虚拟时间下：调度器空闲时会把逻辑时钟推进到下一个待触发的定时器或请求截止时间，因此 `send_after` 定时器与 `.ask` 超时无需真实休眠即可完成。失败时报告测试名和末尾表达式所在的行列；没有末尾表达式时定位到测试名。测试失败或未找到测试均返回非零退出码。普通构建不包含测试处理器。参见[标准库测试](../../../examples/stdlib-tests.wings)。

`wings fmt [input]` 就地格式化指定源文件或包入口，保留注释、字面量和语句换行。`wings fmt --check [input]` 只检查格式，不写文件。`wings api` 输出 Markdown 参考，签名来自编译器和编辑器使用的同一份内置注册表。`wings check --deny-warnings` 保持普通检查的输出，但存在告警时返回非零退出码；`wings explain W001` 和 `wings explain W002` 输出各告警的触发条件、最小示例和修正方法。`wings check --capabilities` 输出所选包 Actor 推导出的宿主能力。

## 启动 HTTP API

API 模板由 [wings-web](https://github.com/wings-lang/wings-web) 提供。在工作目录中克隆一次即可。已有本地副本时，跳过克隆，将 `--template` 指向其中的 `templates/api` 目录。初始化可离线完成，不会添加包依赖。

```sh
git clone https://github.com/wings-lang/wings-web.git
wings init api --template ./wings-web/templates/api
wings run api -- --http 127.0.0.1:8080
```

模板路径须为绝对路径或以 `./`、`../` 开头。只读取 `main.wings` 和 `README.md` 两个 UTF-8 普通文件，每个最多 64 KiB，不执行模板脚本。

另开终端执行 `curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add`，处理器返回 `42`。部署步骤见[构建与应用打包](../applications/build.md)。
