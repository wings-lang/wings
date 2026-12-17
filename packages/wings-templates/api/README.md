# Wings HTTP API

Run `wings check`, then `wings run -- --http 127.0.0.1:8080` with `wings-vm` installed beside `wings`.

From another terminal:

```sh
curl -s http://127.0.0.1:8080/healthz
curl -s -H 'Content-Type: application/json' -d '[20,22]' http://127.0.0.1:8080/add
```

The `add` handler returns `42`. Change the handlers in `src/main.wings` to define your own endpoints.
