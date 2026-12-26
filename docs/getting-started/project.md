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

`wings test [input] [--frozen] [--affected] [--filter <name>] [--seed <n>] [--replay <file>]` checks the entry first, then discovers tests in path order across the package, including unimported `.wings` files. Each file can contain up to 64 uniquely named tests. `--filter` selects exact names across files; `--affected` selects modified files and their transitive local importers (conservatively falling back to all tests on manifest/deletion/rename or host-override changes). `--seed <n>` supplies deterministic input to `test_seed()` or `pub on run(seed: int) -> bool`; failing tests save a replay record and deterministic virtual-time trace that can be re-executed with `wings test --replay <file>`. Pass a file to limit execution to that file. Directory traversal skips dependencies, nested packages, symlinks, `.git`, `target` and `vendor`. No matches or any failure returns a nonzero status.

Each case runs in a fresh runtime without host grants, limited to 5 million steps and 15 seconds. End a test with a boolean expression or use `assert_eq(actual, expected)` for `int`, `float`, `bool` and `str`. Both operands run once. Failures include the file, line, column, expected value and actual value. Normal builds exclude test handlers.

Use `run_actor(Scenario)` as the sole test expression to run a local parameterless actor’s `pub on run -> bool`. The virtual clock advances to the next timer or request deadline when idle.

Run `wings test examples/test-async-host.wings --mock-host ScriptedHost` to replace `hostcall_async` and `native_async` in the test file and its imports. Each call goes to a fresh instance of a parameterless actor declared in the test file with `pub on request(name: str, payload: bytes) -> bytes`. The compiler checks the original call first. Native calls use `native.<library>` and the encoded method and arguments. Timeouts, callback context and cancellation still apply. The mock itself cannot make asynchronous host calls. Synchronous calls are not replaced.

Delay a reply to test a timeout or use `fail` in the mock to test failure **after** admission. To simulate rejection **before** admission, run `wings test examples/test-host-rejection.wings --reject-host io.test`. The submitting handler fails at the call site after evaluating arguments. No request or callback is created. The caller can observe `Reply::Failed`. The flag matches an exact asynchronous capability name, including `native.<library>`, and takes precedence over `--mock-host` for that name. It does not start a real driver. For stateful service doubles shared across requests within one test case without host grants, declare a `service` contract and inject an `impl` actor via parameterized `spawn` (see [service double tests](../../examples/test-service-double.wings) and [Actors and PIDs](../actors/pid.md)). See also [async tests](../../examples/test-async-host.wings) and [standard library tests](../../examples/stdlib-tests.wings).

`wings fmt [input]` formats the selected file or the same package scope in place, preserving comments, literals and statement line breaks. `wings fmt --check [input]` reports unformatted input without writing. `wings api` prints a Markdown reference generated from the same built-in signatures used by the compiler and editor; `wings api <app> [--frozen] --format json` derives a language-neutral JSON contract from the application's public RPC allowlist and HTTP routes. `wings check --deny-warnings` keeps the normal check output but returns a nonzero status when warnings remain; `wings explain <code>` (`W001`–`W005`) prints each warning's trigger and fix. `wings check --capabilities` prints derived host capabilities and `wings check --effects` prints per-handler side-effect and error-path summaries.

## Start an HTTP API

The API starter lives in [wings-web](https://github.com/wings-lang/wings-web). Clone it once in a working directory. If you already have a checkout, skip the clone and point `--template` at its `templates/api` directory. Initialization is offline and does not add a package dependency.

```sh
git clone https://github.com/wings-lang/wings-web.git
wings init api --template ./wings-web/templates/api
wings run api -- --rpc add --http 127.0.0.1:8080
```

A template path must be absolute or start with `./` or `../`. Only `main.wings` and `README.md` are read (regular UTF-8 files up to 64 KiB each). No template hooks run.

In another terminal, run `curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add`. The handler returns `42`. For deployment, see [Build and bundle](../applications/build.md).
