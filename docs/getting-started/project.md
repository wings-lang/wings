---
order: 4
---

# Create a project

[Install](install.md) matching versions of `wings` and `wings-runtime` in the same directory. The basic app and library templates ship inside `wings`; initialization needs no network access. Use a new or empty directory. `wings init .` uses the current directory.

## Create an app and a library

```sh
wings init arithmetic --lib
wings check arithmetic
wings init service
cd service
wings add math ../arithmetic
```

The library exports `twice` from `src/lib.wings`. `add` records its directory under the alias `math` in the application's `wings.json`. The generated compiler version must match `wings --version`. `wings init --lib` sets the library’s own `version` to `0.0.1`.

## Use the library

Replace the counter in `service/src/main.wings` with:

```wings
import "@math" { twice }
actor Main { pub on calculate(value: int) -> int => twice(value) }
```

From `service/`, check the application and send a message:

```sh
wings check
echo '{"message":"calculate","args":[21]}' | wings run -- --rpc calculate
```

Expect `{"reply":42}`. Libraries can be checked on their own, but need an application to run. See [Modules](../language/modules.md) for dependency rules.

## Test, format and inspect APIs

Add tests at file scope, alongside the functions or actors they use:

```wings
test "a positive total" {
  let items = [-1, 2, 3]
  items.filter(|item| item > 0).sum() == 5
}
```

`wings test [input] [--frozen]` compiles up to 64 uniquely named tests in the selected file or package entry. Imports resolve normally; dependency tests are not run. The test body must return `bool`. Only `true` passes. Each case starts a fresh runtime without host grants, limited to 5 million steps and 15 seconds. Cases run in test-mode virtual time: when the scheduler is idle it advances the logical clock to the next pending timer or request deadline, so `send_after` timers and `.ask` timeouts complete without real sleeping. A failure reports the test name and the location of the final expression (or the test name if there is no final expression). The command returns a nonzero status on failure or if no tests were found. Normal builds exclude test handlers. See [the standard library tests](../../examples/stdlib-tests.wings).

`wings fmt [input]` formats the selected file or package entry in place, preserving comments, literals and statement line breaks. `wings fmt --check [input]` reports unformatted input without writing. `wings api` prints a Markdown reference generated from the same built-in signatures used by the compiler and editor. `wings check --deny-warnings` keeps the normal check output but returns a nonzero status when warnings remain; `wings explain W001` and `wings explain W002` print each warning's trigger, minimal example and fix. `wings check --capabilities` prints the host capabilities derived from the selected package's actors.

## Start an HTTP API

The API starter lives in [wings-web](https://github.com/wings-lang/wings-web). Clone it once in a working directory. If you already have a checkout, skip the clone and point `--template` at its `templates/api` directory. Initialization is offline and does not add a package dependency.

```sh
git clone https://github.com/wings-lang/wings-web.git
wings init api --template ./wings-web/templates/api
wings run api -- --http 127.0.0.1:8080
```

A template path must be absolute or start with `./` or `../`. Only `main.wings` and `README.md` are read (regular UTF-8 files up to 64 KiB each). No template hooks run.

In another terminal, run `curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add`. The handler returns `42`. For deployment, see [Build and bundle](../applications/build.md).
