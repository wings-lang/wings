---
order: 1
---

# 工程结构

应用包含源码入口、导入模块和独立构建目录。源码目录的命名可以自行决定。

```text
rooms/
  wings.json
  src/
    main.wings
    room.wings
    messages.wings
  lib/
    math.wings
```

## 依赖方向

在 `messages.wings` 中声明共享命令和回复类型，由 `room.wings` 和 `main.wings` 分别导入。入口导入房间 Actor，房间模块不反向导入入口。

[配置 wings.json](../getting-started/project.md)
