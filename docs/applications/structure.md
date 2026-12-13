---
order: 1
---

# Project structure

An application has a source entry, imported files and a separate build output. The directory layout is up to you.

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

## Dependency direction

Keep shared command and reply types in `messages.wings`. Import them from `room.wings` and `main.wings`. Import the room actor into `main.wings`, not the reverse.

[Configure wings.json](../getting-started/project.md)
