# Wings counter

Run in this directory with `wings` and `wings-runtime` installed together:

```sh
wings check
wings test
printf '%s\n' '{"message":"inc","args":[3]}' '{"message":"get","args":[]}' | wings run
```

Both replies contain `3`. Edit `src/main.wings` to change the handlers.
