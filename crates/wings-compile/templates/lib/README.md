# Wings library

Run `wings check` here. The public declarations in `src/lib.wings` are the library interface.

In a consuming project, run `wings add math ../path-to-library` with the relative path to this directory. Import the function in the application:

```wings
import "@math" { twice }

actor Main {
  on calculate(value: int) -> int => twice(value)
}
```
