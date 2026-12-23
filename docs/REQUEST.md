# Trace a request through rs-approuter

[Runtime and state](INTERNALS.md) · [Route descriptor](../examples/public.json) · [Router tests](../tests/router.rs)

## Example

- Request — `GET /api/books?limit=2`
- Destination — `catalog` at `https://api.example/v1/`
- Route — `^/api/(.*)$` → `/$1`, methods `GET` and `HEAD`
- Result — `GET https://api.example/v1/books?limit=2`

## Startup

1. [`main`](../src/main.rs) calls `protect(from_env()?)` before binding the listener.
2. [`from_env`](../src/tenants.rs) builds one application, a static host map, or a provider with subscription callbacks.
3. [`Config::with_services`](../src/config.rs) compiles route expressions, checks capture references, expands scopes and resolves static destinations. Invalid configuration stops startup for eagerly loaded apps.
4. [`App::new`](../src/lib.rs) creates the HTTP client and application state. Axum shares the app through `Arc<App>`.
5. The listener accepts connections. `SIGTERM` or `SIGINT` starts graceful HTTP shutdown. Set a platform deadline for stalled connections.

## Request path

1. **Admit** — [`admit`](../src/runtime.rs) handles health and metrics first. Other requests consume rate budget, acquire a concurrency permit and receive a trace context.
2. **Select the app** — [static tenants](../src/tenants.rs) and [subscriptions](../src/subscriptions.rs) use the exact `Host`.
3. **Run extensions** — [`handle`](../src/lib.rs) calls `before` hooks in registration order. A returned response skips later hooks and dispatch, including route authorization.
4. **Validate** — `dispatch` checks the path and, for identity-enabled apps, compares the host with the configured origin. Identity callbacks and logout precede normal routes. A configured `welcomeFile` redirects `GET /` and `HEAD /` with `307`.
5. **Match** — scan routes in declaration order against `/api/books`. The query stays separate. The first matching path and method wins. Here `$1` is `books`.
6. **Rewrite** — expand `/$1` to `/books` and validate again.
7. **Apply policy before forwarding** — check preflight, identity, scopes and CSRF as applicable. This public `GET` needs no login.
8. **Send** — `scoped_url` joins `./books` to the destination base and checks the origin and base prefix. `forward` restores `limit=2`, then constructs the upstream request from selected headers and streams the body. The client uses a 30-second timeout and does not follow redirects.
9. **Return** — copy the upstream status and selected headers. Apply successful route cache and CSRF settings, then CORS headers. `handle` adds configured headers, cache restrictions and affinity cookies as applicable.
10. **Unwind** — run `after` hooks in reverse order for every entered hook, including the one that returned early. The outer middleware records header latency and attaches the permit to the body.

## Route decisions

| Request against the example | Result |
|---|---|
| `GET /api/books?limit=2` | Forward to `/v1/books?limit=2` |
| `HEAD /api/books` | Forward `HEAD` to the same path |
| `POST /api/books` | `405` with `Allow: GET, HEAD` unless a later route accepts `POST` |
| `GET /books` | `404` because no source matches |
| `GET /api//books` | `400` before route matching |

- Method mismatch continues the search. If every matching route rejects the method, `Allow` contains the sorted, deduplicated methods.
- Once a route accepts the method, failed authorization ends dispatch. Later routes cannot grant access.
- `safe_path` checks each decoded segment for invalid UTF-8, dot segments, separators, percent signs, query or fragment delimiters and control characters.

## Browser policy

1. **Preflight** — `OPTIONS` with `Access-Control-Request-Method` uses the requested method for route selection. A matched route returns `204` for a CORS grant or `403` otherwise. No session lookup or backend call runs.
2. **Actual request** — [CORS rules](../src/policy.rs) control response headers. A missing grant alone does not stop an ordinary request from reaching the backend.
3. **Fetch** — on a CSRF-enabled route, send `X-CSRF-Token: Fetch` with `GET` or `HEAD`. A successful response returns the token and sets `__Host-cap-router` if needed. Keep both.
4. **Write** — return the cookie and token together. A missing, expired or mismatched pair yields `403` with `X-CSRF-Token: Required`. A verified bearer on a protected route bypasses this check.
5. **Cache** — `handle` sets `Cache-Control: no-store` when the app has identity configured or the response carries a CSRF token.

## Backend selection

| Backend | Action in [`forward`](../src/lib.rs) |
|---|---|
| Local file | Decode the relative path, append `index.html` for directories, canonicalize and require a regular file under the root. `HEAD` skips the body. |
| Redirect | Return `307` to the configured path. |
| User API | Read the authenticated profile in memory. |
| HTML5 repository | Use the app-runtime URL and repository grant. `UI_DIR` strips the first path segment and serves local files instead. `HTML5_REPO_URL` overrides the endpoint. |
| Static destination | Use the configured base. `forwardAuthToken` requires a protected route and a secure target. |
| Bound destination | Resolve the name through the [Destination service](../src/destination.rs). See [credentials and caching](INTERNALS.md#destination-and-repository-flows). |

## HTTP and WebSocket lifetimes

- **Request headers** — forward selected content, conditional, range, OData and tracing headers. Construct upstream `Authorization` and `Cookie` separately. `X-CSRF-Token` stays at the router.
- **Response headers** — pass selected metadata such as `ETag`, `Content-Range` and `Retry-After`. Store destination cookies in the authenticated user's jar when available. Upstream `Set-Cookie` and `Location` are absent from the HTTP response allowlist.
- **HTTP bodies** — each proxied direction has a 16 MiB limit. A known oversized request returns `413`. A known oversized upstream response becomes `502`. An unknown-length stream can fail after partial delivery. A committed status cannot change. Handle incomplete writes at the backend.
- **Upgrade** — require WebSockets enabled, a destination, `GET` and a WebSocket upgrade. A supplied `Origin` must equal `https://` plus `Host`.
- **Tunnel** — after a valid `101`, Tokio copies bytes in both directions. The task holds a permit until completion, cancellation or timeout. Authenticated tunnels use the remaining access-token lifetime at upgrade. Public tunnels have a 24-hour limit.

## Reproduce the checks

Run from the repository root. Each command selects a local test.

```sh
cargo test --locked --test router ordered_destinations
cargo test --locked --test router policies
cargo test --locked --test router local_and_hooks
cargo test --locked --test router proxy_limits
cargo test --locked --test process live_websocket
```
