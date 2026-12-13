---
order: 5
---

# Wings Rooms

The [registry](../../examples/rooms/src/main.wings) maps each room ID to a distinct [Room actor](../../examples/rooms/src/room.wings). Only that actor owns the membership map. The HTTP caller gets the room's reply on the original request.

## Run from source

Run these commands from the repository root. The published `0.0.4` CLI lacks [HTTP routing](../applications/serve.md). The bundle directory must not exist on the first build. Reuse it when restarting the service.

```sh
cargo build --locked -p wings-compile -p wings-vm --bins
target/debug/wings-compile build-app examples/rooms -o target/rooms
target/debug/wings-vm serve --trusted target/rooms --workers 2 \
  --http 127.0.0.1:8080 --http-route rooms:Room:join,leave,members
```

## Check isolation

In a second terminal, create two rooms and add user 7 to room 1 only:

```sh
post() { curl -sS -H 'Content-Type: application/json' -d "$2" "http://127.0.0.1:8080/$1"; }
post create '[1]'
post create '[2]'
post rooms/1/join '[7]'
post rooms/1/members '[]'
post rooms/2/members '[]'
post rooms/1/leave '[7]'
post rooms/1/members '[]'
```

The three `reply.int_list` values should be `[7]`, `[]`, and `[]`. Member order is unspecified. `create`, `join`, and `leave` return `created`, `joined`, and `left` in `reply.string`. Repeating them returns `exists`, `present`, and `absent` without changing state. An unknown room returns HTTP 404.

## Limits and tests

Room and user IDs are positive integers. Nonpositive IDs passed in the JSON body return `invalid_id`. With default VM settings, the example accepts 128 rooms and 32 users per room. Additional entries return `full`. The user limit leaves heap space to build the list reply with `[user_id, ..result]`.

All state lives in memory. Empty rooms stay registered and restarting the service clears the registry. Idle reclamation and restart handling belong to `0.0.6`. Run `python3 scripts/verify_rooms.py` after building the binaries to check isolation, capacity, HTTP pipelining and concurrent access on temporary loopback ports.

[Preview roadmap](../roadmap.md)
