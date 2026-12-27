# Wings Server-Side Rendering: From Full Pages to Live Views

**English** | [简体中文](SSR.zh-CN.md)

Choose how much interaction each page needs. Start with Wings functions that render a complete HTML page (B). Reuse those functions for HTML fragments delivered through htmx and server-sent events (B+). Add a LiveView-style view (C) only when a page needs server-side UI state and frequent two-way interaction. All three modes can coexist in one application.

**Status:** This branch uses sibling source checkouts. `wings-web` provides HTTP, HTML, sessions, SSE and WebSocket. `wings-live` depends on `wings-web` and provides the view protocol, incremental rendering and TypeScript client. `wings-examples/examples/rooms-ssr` integrates all three modes. [Wings Rooms](docs/examples/rooms.md) remains the RPC baseline. Separate repositories do not require separate services.

## What Exists Today

| Need | Available today | Work remaining |
| --- | --- | --- |
| Render HTML in an external framework | Call allowed actor handlers over [`--http` JSON-RPC](docs/applications/serve.md) | The external application owns pages and browser sessions |
| Serve HTML from Wings | Explicitly grant [`--host-io io.tcp.listen`](docs/applications/hostcall.md) and use `wings-web` (`@web/http`, `@web/html`, `@web/session`) for bounded HTTP parsing, forms/cookies, HTML escaping and page rendering | A reverse proxy handles TLS and static asset caching |
| Push updates | `@web/sse` coalesces snapshots, `@web/ws` handles handshakes, fragmented frames and keepalive pings, and `@live` batches versioned changes (components, keyed rows, streams, text, form-synced attributes, ACK/loading, URL/navigation commands, hooks and `w-ignore`) | TODO: evaluate compiler inference for template dependencies; components declare them explicitly today (with optional runtime `verify_dependencies`) |

Applications with a React frontend can keep rendering separately (A). Native SSR does not require embedding a JavaScript engine in Wings Runtime or starting a React rendering subprocess (D). The existing `wings-http` package makes outbound requests. Granting `io.tcp` does not enable listening.

Wings Runtime handles scheduling, isolation, connection lifetimes, backpressure and [resource limits](docs/applications/limits.md). Wings packages or applications handle HTTP encoding and decoding, routing, authorization, HTML components and streaming protocols. A reverse proxy handles TLS and static assets. Start with modules organized by responsibility and extract shared packages when a second consumer needs them.

## B: Full-Page SSR (Implemented)

The first usable flow lets a visitor inspect, join and leave a room without JavaScript.

1. `GET /rooms/42` queries the room actor. The page layout renders the member list component and returns `text/html; charset=utf-8`.
2. `POST /rooms/42/join` identifies the user from the session, checks the form, permissions and CSRF token, then asks the room actor to admit the user. The room actor enforces capacity and handles duplicate joins.
3. On success, return `303 See Other` to the room page. Refreshing only repeats the read. If a write times out, check membership before retrying: the change may already have taken effect.

The HTTP layer must handle requests split across reads, bound header size, body size and read time, and reject unsupported framing. Components receive only the data they render. They do not read sockets or mutate domain state. Keep ordinary `str` values distinct from escaped `Html` fragments. Escape text and attributes for their respective contexts and validate URL schemes separately. Give the member list a stable `id="room-members"` and use the same rendering function for full pages and fragments.

**Acceptance:** With JavaScript disabled, visitors can join and leave. Refreshing does not resubmit a form. Full and missing rooms produce clear feedback. Input containing HTML metacharacters appears as text. Oversized or stalled requests cannot hold connections indefinitely.

## B+: HTML Fragments and SSE (Implemented)

Keep the forms and full-page responses from B. The Rooms TypeScript client submits the join and leave forms with the htmx-compatible `HX-Request: true` header without loading htmx. The server returns only the member list. Other browsers subscribe to `GET /rooms/42/events` over SSE. Both form requests and SSE preserve the current filter and pagination settings. Both submission paths use the same authorization checks and domain operations.

On first connection and on reconnect, register the subscription before reading the current membership snapshot. This covers changes between the initial render and subscription. Form responses and SSE snapshots carry an increasing version scoped to one room instance. The browser applies only newer snapshots. Resynchronize when a room is recreated instead of reusing the previous instance's version. Keep only the latest pending snapshot for a slow connection. Disconnect at the buffer limit and fetch a fresh snapshot on reconnect.

**Acceptance:** Open the room in two browsers. When one visitor joins, the other sees the change without refreshing. A late form response cannot overwrite a newer push. Reconnecting reveals changes made while offline, and a slow client does not block other subscribers. Pages that only need one-way push can stop here.

## C: Stateful Live Views (Implemented)

The initial `GET` still follows B. When the browser connects over WebSocket, validate the origin, session and room access before creating a view actor for that page. Login sessions, pages and connections have separate lifetimes.

| Role | State owned | On disconnect |
| --- | --- | --- |
| Room actor | Members, capacity and domain version | Keep members and follow the room's existing idle cleanup rules |
| Session layer (optional actor) | User identity and session expiry | Expire according to session policy, independently of any tab |
| View actor | Filters, pagination and render version for one page | Unsubscribe and stop; rebuild from a domain snapshot on reconnect |
| Connection owner actor | Connection handles, protocol parsing and bounded write queues | Release the connection and notify the view; one actor can manage a shard of connections |

Opening `/rooms/1?mode=live` connects to `/rooms/1/live`. The client translates `w-click`, `w-submit`, `w-change`, `w-input`, `w-keydown` (`w-key`), `w-focus` and `w-blur` (with `w-debounce`/`w-throttle` and `w-disable-with` loading states) to `{event, params, ref}`. The view actor checks the event allowlist, passes `event.ack_ref` to acknowledge completion, and delegates domain mutations to the room actor. Connection handles stay with their owner, which handles fragmented frames, heartbeats and bounded `Outbox` delivery. A full queue or oversized snapshot closes the connection rather than skipping versions.

Render the complete layout on mount, layout changes or resynchronization. `region` skips builders whose declared inputs have not changed (and can fail fast when `verify_dependencies` is enabled). `region_with_fallback` and single-source `section` / `render_sections` avoid full-root resets on local structural changes. `render_with` compares text, form-synced attributes, components and rows with stable IDs, and supports uncached `stream_*` operations alongside `push_patch`, `replace_patch`, `redirect` and `push_event` commands. An abbreviated batch:

```json
{"version":12,"ops":[{"op":"text","target":"member-count","value":"Members (2/4)"},{"op":"attr","target":"room-members","name":"data-total","value":"2"}]}
```

`version` sequences updates within the current view independently of the room's domain version. The client ignores stale updates. If it misses a sequence number or a target, it rolls back any partial batch and requests a `reset` of the whole `room-panel`. Reconnects start with a fresh snapshot and ignore late messages from the previous connection. Membership changes reuse unchanged nodes and leave forms outside the panel intact.

**Acceptance:** Two tabs for one user can filter independently while sharing the same membership data. Updating the list leaves form input outside it intact. Closing one tab releases its subscription and view without affecting the other. Reconnecting shows current domain state.

## Local verification

Use matching sources for the four repositories, Node.js 22.18+ and Chrome. From this repository root:

```sh
cargo build --release --locked -p wings-compiler -p wings-runtime --bins
export WINGS_BIN_DIR="$PWD/target/release"
(cd ../wings-live && npm ci && npm test)
python3 ../wings-examples/scripts/verify_rooms_ssr.py
python3 ../wings-examples/scripts/live_rooms.py --browser --views 8
```

Run `python3 ../wings-examples/scripts/live_rooms.py --preview` and open the printed local URL in two tabs. Join in one tab and filter members in the other. The preview uses a demo session, binds only to loopback and exits on Ctrl+C or after one hour.

Rooms sets child capacities by type with [`--spawn-heap`](docs/applications/limits.md). Verification includes a 32-member room. The loopback sample reports process RSS deltas for connections and views together, time from batch start to reply, and compact JSON sizes. It does not measure isolated actor heaps or establish production capacity.
