---
order: 4
---

# Create a project

With the source build, create `lib/math.wings` and `src/main.wings` in an empty project directory.

## Export a function

`lib/math.wings`

```wings
pub fn square(x: int) -> int => x * x
```

## Set the entry point

`wings.json`

```json
{ "entry": "src/main.wings", "dependencies": { "math": "lib/math.wings" } }
```

`src/main.wings`

```wings
import "@math" { square }
actor Main { on run -> int => square(4) }
```

## Call the handler

```sh
wings-compile check .
wings-compile build-app . -o app
echo '{"message":"run","args":[]}' | wings-vm serve --trusted app
```

Expect `{"reply":16}`. For path resolution and visibility, see [Modules](../language/modules.md).
