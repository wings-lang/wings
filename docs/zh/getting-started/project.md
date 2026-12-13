---
order: 4
---

# 创建多文件工程

使用源码版工具链，在一个空工程目录中创建 `lib/math.wings` 和 `src/main.wings`。

## 导出函数

`lib/math.wings`

```wings
pub fn square(x: int) -> int => x * x
```

## 指定入口

`wings.json`

```json
{ "entry": "src/main.wings", "dependencies": { "math": "lib/math.wings" } }
```

`src/main.wings`

```wings
import "@math" { square }
actor Main { on run -> int => square(4) }
```

## 调用入口

```sh
wings-compile check .
wings-compile build-app . -o app
echo '{"message":"run","args":[]}' | wings-vm serve --trusted app
```

预期回复 `{"reply":16}`。路径解析和可见性规则见[模块与导入](../language/modules.md)。
