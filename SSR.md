# Wings Server-Side Rendering: From Full Pages to Live Views

**English** | [简体中文](SSR.zh-CN.md)

Choose how much interaction each page needs. Start with Wings functions that render a complete HTML page (B). Reuse those functions for HTML fragments delivered through htmx and server-sent events (B+). Add a LiveView-style view (C) only when a page needs server-side UI state and frequent two-way interaction. All three modes can coexist in one application.

**Status:** B (full-page SSR), B+ (htmx + SSE), and C (stateful LiveView) are implemented in [`wings-web`](https://github.com/wings-lang/wings-web) (`@web/http`, `@web/html`, `@web/session`, `@web/sse`, `@web/ws`, `@web/live`, and `client/wings-live.js`) and [`wings-examples/examples/rooms-ssr`](https://github.com/wings-lang/wings-examples/tree/main/examples/rooms-ssr), verified end-to-end by `scripts/verify_rooms_ssr.py` and `client/wings-live.test.mjs`. The original [Wings Rooms](docs/examples/rooms.md) remains as the RPC baseline application.

## What Exists Today

| Need | Available today | Work remaining |
| --- | --- | --- |
| Render HTML in an external framework | Call allowed actor handlers over [`--http` JSON-RPC](docs/applications/serve.md) | The external application owns pages and browser sessions |
| Serve HTML from Wings | Explicitly grant [`--host-io io.tcp.listen`](docs/applications/hostcall.md) and use `wings-web` (`@web/http`, `@web/html`, `@web/session`) for bounded HTTP parsing, forms/cookies, HTML escaping and page rendering | A reverse proxy handles TLS and static asset caching |
| Push updates | `wings-web` provides `@web/sse` (latest-snapshot coalescing and slow-client eviction), `@web/ws` (pure Wings RFC 6455 SHA-1 handshake and framing), `@web/live` (`replace`/`append`/`remove`/`reset` patches), and `client/wings-live.js` | Consider finer-grained DOM diffs only if measurements show component replacement is a bottleneck |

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

Keep the forms and full-page responses from B. When htmx submits the same form, the server can return just the member list. Other browsers subscribe to `GET /rooms/42/events` over SSE and update that region when membership changes. Both submission paths use the same authorization checks and domain operations.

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

The browser sends declared events and their parameters. The view actor validates each event, asks the room actor to apply domain changes and renders the affected HTML using the components from B. Connection handles stay with their owner. The view sends it messages to request writes. Start with component replacement by stable ID (`replace`) and full view resynchronization (`reset`). For example:

```json
{"op":"replace","target":"room-members","version":12,"html":"<ul id=\"room-members\"><li>7</li></ul>"}
```

Here `version` sequences updates within the current view, independently of the room's domain version. The client ignores duplicate or stale updates and requests a `reset` if it misses a sequence number or cannot find a target. On reconnect, start with a full snapshot of the new view and discard late messages from the old connection. Consider finer-grained DOM diffs only if measurements show that component replacement is too expensive.

**Acceptance:** Two tabs for one user can filter independently while sharing the same membership data. Updating the list leaves form input outside it intact. Closing one tab releases its subscription and view without affecting the other. Reconnecting shows current domain state.
