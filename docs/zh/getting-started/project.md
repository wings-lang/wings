---
order: 4
---

# 创建多文件工程

使用[源码版工具链](install.md)，将 `wings` 和 `wings-vm` 放在同一目录。基础应用和库模板内嵌在 `wings` 中，初始化不需要联网。目标目录必须为空或尚不存在。`wings init .` 使用当前目录。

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
actor Main { on calculate(value: int) -> int => twice(value) }
```

在 `service/` 中检查应用并发送消息：

```sh
wings check
echo '{"message":"calculate","args":[21]}' | wings run
```

预期回复 `{"reply":42}`。库可单独检查，运行时需要应用入口。依赖规则见[模块与导入](../language/modules.md)。

## 启动 HTTP API

API 模板由 [wings-web](https://github.com/wings-lang/wings-web) 提供。在工作目录中克隆一次即可。已有本地副本时，跳过克隆，将 `--template` 指向其中的 `templates/api` 目录。初始化可离线完成，不会添加包依赖。

```sh
git clone https://github.com/wings-lang/wings-web.git
wings init api --template ./wings-web/templates/api
wings run api -- --http 127.0.0.1:8080
```

模板路径须为绝对路径或以 `./`、`../` 开头。只读取 `main.wings` 和 `README.md` 两个 UTF-8 普通文件，每个最多 64 KiB，不执行模板脚本。

另开终端执行 `curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add`，处理器返回 `42`。部署步骤见[构建与应用打包](../applications/build.md)。
