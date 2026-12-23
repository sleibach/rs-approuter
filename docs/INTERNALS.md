# Router internals

[Step-by-step request trace](REQUEST.md) · [Configuration](../README.md#configure-an-application) · [Test coverage](../COVERAGE.md)

## Request path

```mermaid
flowchart TD
    CF[Ingress] --> Gate{Runtime}
    Gate --> Probes[Health or metrics]
    Gate -->|Admitted| Host[Host or subscription dispatch]
    Host --> Hooks[Before hooks]
    Hooks -->|Early response| Exit
    Hooks --> Match[Validate path and select route]
    Match --> Policy[Method, origin, identity, scope and CSRF]
    Policy --> Local[File, redirect or user API]
    Policy --> HTML[HTML5 repository]
    Policy --> API[Named destination]
    API --> Proxy[HTTP stream or WebSocket]
    HTML --> Stream[HTTP stream]
    Stream --> Exit
    Local --> Exit[Headers and reverse after hooks]
    Proxy --> Exit
    Exit --> Client[Response body]
```

- **Process** — [`main`](../src/main.rs) wraps the Axum router in [`protect`](../src/runtime.rs). All tenants share one rate window and semaphore. Library users must wrap the outer router to enable these controls.
- **Application** — each [`App`](../src/lib.rs) owns a pooled HTTP client, routes, service grants, sessions and anonymous CSRF state. Tenant routers keep these separate.
- **Request** — a concurrency permit stays with the response body. Upgraded connections retain a copy. Slow readers and open tunnels consume slots.
- **Extension** — trusted Rust hooks can change headers or bypass dispatch. Keep credentials, cookies, full URLs, bindings and raw error chains out of logs.

## Identity and trust

- `RS_PROVIDER` and `RS_ORIGIN` select XSUAA or IAS and the trusted public origin. `RS_IDENTITY` supplies explicit endpoints.
- Configure ingress to validate `Host`. The router builds callback URLs from the configured origin.
- [`dispatch`](../src/lib.rs) checks identity only on protected routes. If the route lists scopes, **one matching scope suffices**. [Configuration](../src/config.rs) expands `$XSAPPNAME` at load time.

### Browser login

1. A protected `GET` accepting `text/html` without a valid identity starts login. Other unauthenticated requests receive `401`.
2. [`Sessions::login`](../src/identity.rs) stores the return URI and PKCE verifier, sets `__Host-rs-login` and redirects with an S256 challenge.
3. `GET /login/callback` compares the state parameter with the cookie, consumes the pending login, exchanges the code and reads the subject from UserInfo.
4. The router stores the tokens and profile in memory. The browser receives an opaque `__Host-rs-session` cookie with `Secure`, `HttpOnly` and `SameSite=Lax`.
5. On a protected request within 30 seconds of access-token expiry, `User::refresh` locks the session and rechecks expiry. Concurrent requests reuse a successful refresh. New scopes and refresh tokens replace previous values when supplied.
6. Same-origin `POST /logout` removes the local session, cancels associated tunnels and attempts token revocation when configured. Revocation is best effort.

### API tokens

1. A `Bearer` credential takes precedence over the session cookie. Verification failure never falls back to the cookie.
2. [`Trust::verify`](../src/trust.rs) requires RS256 and a key ID. It fetches keys only from the configured JWKS URL. An unknown key can fail until the five-minute cache expires.
3. Verify signature, issuer, audience, subject, expiry, issued time and any not-before time. [`Provider::bearer`](../src/identity.rs) accepts the client ID or app name as audience and checks access-token claims.
4. Build a request-local user and evaluate route scopes. Bearer requests do not share a browser session's destination cookies.

### State lifetime

| State | Owner | Limit or eviction |
|---|---|---|
| Pending login | App | 8,192 entries, five minutes, single use |
| Browser session | App | 8,192 entries, fixed one hour with refresh, otherwise the shorter of token lifetime and one hour |
| [CSRF pairs](../src/policy.rs) | Authenticated user or anonymous app store | 8 per user or 8,192 anonymous, 30 minutes |
| Destination cookies | User and destination name | Held in a separate cookie jar per name |
| Logout replay IDs | App | 8,192 entries, 360 seconds |

### Multiple instances

- `JSESSIONID` triggers Cloud Foundry affinity before the OAuth redirect. Gorouter supplies its own affinity cookie. A restart loses in-memory sessions and pending logins.
- `POST /logout/backchannel` accepts a form-encoded `logout_token`. It requires the client audience, subject, expiry, a fresh issued time, a unique token ID, the logout event and no nonce. A supplied `sid` must match the profile.
- Logout invalidates matching sessions on the receiving instance. Use external fan-out or shared state to invalidate sessions across instances.

## Destination and repository flows

1. [`Config::with_services`](../src/config.rs) prefers a static destination. If the name is absent, a Destination service binding must exist.
2. [`Services::resolve`](../src/destination.rs) checks the public cache for anonymous requests. On a miss, it obtains a service grant and looks up the destination by name. Authenticated lookups include `X-user-token`.
3. **Internet** — use `NoAuthentication` or the returned `Authorization` header for Basic, OAuth client credentials or user token exchange. User token exchange requires an authenticated user.
4. **OnPremise** — obtain a separate Connectivity grant and build a proxy client. Principal propagation adds the user token to the proxy headers. The optional location ID selects the Cloud Connector.
5. **HTML5 repository** — [`App::bearer`](../src/lib.rs) uses a separate app-runtime grant. Repository requests skip Destination service lookup.

| Cached value | Reuse rule |
|---|---|
| Destination or Connectivity grant | One refresh at a time per service. Cache for `min(expires_in, 3600) − 30` seconds when expiry exceeds 30 seconds. |
| Public destination | 30 seconds by name, anonymous Internet requests with `NoAuthentication` only |
| HTML5 repository grant | Default expiry 300 seconds, maximum 86,400 seconds. Refresh when 30 seconds or less remain. |

- User-specific targets, exchanged tokens and proxy clients stay out of the public destination cache.
- Independently routable backends must enforce their own authorization.

## SaaS lifecycle

- **Static** — [`RS_TENANTS`](../src/tenants.rs) loads a host map at startup. The embedding API exposes `subscribe` and `unsubscribe` to trusted Rust callers.
- **Dynamic** — [`RS_SUBSCRIPTIONS`](../src/subscriptions.rs) uses an XSUAA provider and preapproved tenant descriptors. Use one mode per deployment.
- **Provisioning** — configure DNS, routing, identity and bindings separately. Accept tenant IDs containing only ASCII letters, digits and hyphens. Callback bodies supply no path, URL, provider or destination.

```json
{
  "directory": "/mnt/router-state",
  "tenants": {
    "tenant.example": {
      "subscription_id": "approved-tenant-id",
      "config": "examples/public.json",
      "destinations": [{"name": "catalog", "url": "https://api.example"}]
    }
  }
}
```

1. The provider verifies a bearer token with `$XSAPPNAME.Callback`. `GET /callback/v1.0/dependencies` returns an empty list.
2. `PUT /callback/v1.0/tenants/{tenantId}` creates a generation marker by atomic rename if absent. Repeated calls return the approved URL without changing the generation.
3. Each tenant request reads the marker. An unchanged generation reuses the router. A new generation loads the descriptor and builds fresh application state.
4. `DELETE /callback/v1.0/tenants/{tenantId}` removes the marker and clears the local router. Other instances check the marker on their next request. An inactive host receives `421`.

Store markers on a protected shared POSIX volume outside served directories. Local Cloud Foundry disk is ephemeral and instance-specific.

## Failure boundaries and operations

### Admission and metrics

1. `/-/health` returns `200` without checking upstreams. `/-/metrics` returns `404` when disabled or `401` for invalid credentials. Both bypass admission and counters.
2. Increment `rs_requests_total` before checking the fixed one-second rate window. `RS_RATE_PER_SECOND=0` disables the rate check.
3. Try to acquire a slot without waiting. `RS_MAX_INFLIGHT` defaults to 128 and accepts 1–65,536. `rs_active` counts occupied slots.
4. Rate or capacity rejection increments `rs_rejected_total` and returns `Retry-After: 1`. These early responses bypass tracing, access logs and `rs_errors_total`.
5. For admitted requests, [`trace`](../src/runtime.rs) preserves a valid version-00 trace ID and flags or generates a new trace. Each request gets a new span ID. `traceparent` travels to HTTP backends and back to the caller.
6. A downstream 5xx increments `rs_errors_total`. `RS_ACCESS_LOG=true` logs method, status, trace ID, span ID and `headers_us`. Timing stops at headers and excludes body transfer.

### Troubleshooting

| Router response | First check |
|---|---|
| `401` or login redirect | Session affinity, bearer issuer, audience and cached signing keys |
| `403` | Route scopes, preflight grant, browser origin or `X-CSRF-Token: Required` |
| `404` or `405` | Path, local file and `Allow` header |
| `421` | Exact host, identity origin and active tenant marker |
| `429` | Process rate window shared by all tenants |
| `502` | Dispatch error, token exchange, destination lookup, upstream transport or response size |
| `503` | Concurrency permits, CSRF store capacity or subscription storage |

- Upstream HTTP statuses also pass through. Correlate trace IDs with backend logs before attributing an error to the router.
- Set `RS_METRICS_TOKEN` to a secret of at least 32 bytes to enable bearer-protected Prometheus output. Restrict ingress to operational endpoints.
- Reserve capacity for rolling updates. Keep the prior artifact and descriptor together. Expect fresh logins as instances retire.

### Local verification

[Process tests](../tests/process.rs) start loopback fixtures. [Live tests](../e2e/README.md) require dedicated Cloud Foundry bindings.

```sh
cargo test --locked --test process authenticated_session
cargo test --locked --test process bound_identity_lifecycle
cargo test --locked --test process caches_only_public_targets_and_service_credentials
cargo test --locked --test process subscriptions_are_authenticated_isolated_and_durable
cargo test --locked --test process admission_and_streams
```
