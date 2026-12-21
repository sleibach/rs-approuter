# How rs-approuter handles a request

The executable uses Axum on Tokio and a pooled reqwest client. A consumer supplies the routing descriptor, service bindings and a trusted public origin. A CAP service is one possible upstream. The library does not interpret CDS models, execute business logic or require a Node runtime.

## Request path

```mermaid
flowchart TD
    CF[Ingress] --> Gate[Health, metrics, admission and trace]
    Gate --> Host[Host or subscription dispatch]
    Host --> Hooks[Before hooks]
    Hooks --> Match[Validate path and select route]
    Match --> Policy[Method, origin, identity, scope and CSRF]
    Policy --> Local[File, redirect or user API]
    Policy --> HTML[HTML5 repository]
    Policy --> API[Named destination]
    API --> Proxy[HTTP stream or WebSocket]
    HTML --> Proxy
    Local --> Exit[Headers and reverse after hooks]
    Proxy --> Exit
    Exit --> Client[Response body]
```

1. [main.rs](../src/main.rs) binds the socket after configuration succeeds. SIGTERM and SIGINT stop acceptance and initiate graceful HTTP shutdown. Configure a platform termination deadline for stalled clients.
2. [runtime.rs](../src/runtime.rs) reserves /-/health and /-/metrics ahead of tenant dispatch. Health is liveness only. All other requests share the process rate window and semaphore. The lease is attached to the response body and cloned into an upgraded connection. A client reading slowly still consumes a slot. The service rejects excess work instead of queueing it indefinitely. Library embedders must call protect on the outermost router to get this behavior.
3. [tenants.rs](../src/tenants.rs) resolves an exact Host value. Each tenant has independent clients, grants, cookie jars, sessions and CSRF state. Only a trusted ingress should set Host. An unknown host gets 421. Never pass an arbitrary browser-supplied host through a rewriting proxy without validation.
4. [config.rs](../src/config.rs) compiles ordered Rust regular expressions and resolves static destinations once. [lib.rs](../src/lib.rs) validates both the input and rewritten paths. The selected upstream origin and base prefix are immutable. The query string is separate from route matching. A route matching the path but not the method yields to later rules before returning 405. A missing route returns 404.
5. [policy.rs](../src/policy.rs) checks exact CORS origins, requested methods and headers. Preflights never invoke a backend. Browser writes require a matching CSRF cookie and token unless the application explicitly exempts that route. Validated bearer clients do not rely on ambient cookies. There are up to eight CSRF entries per authenticated user and 8192 for the anonymous store. A fetch response is non-cacheable.
6. Only explicitly selected headers cross the proxy boundary. Destination bodies stream with backpressure. Known oversized bodies fail before forwarding. If an unknown-length stream exceeds the 16 MiB ceiling, the transfer fails, possibly after the backend has seen a prefix. A response already committed cannot be changed into a 502. Backends must handle incomplete writes safely. No automatic replay of writes is performed.
7. Extension before hooks can short-circuit dispatch. After hooks run in reverse order for hooks that were entered. Hooks are trusted Rust code and may see secrets. Never log the full request, URL, cookies, tokens, binding document or arbitrary error chain.

## Identity and trust

[identity.rs](../src/identity.rs) separates browser sessions from API tokens. RS_PROVIDER and RS_ORIGIN select the XSUAA or IAS binding. RS_IDENTITY is the explicit endpoint alternative. The public origin is configured independently of the Host header.

* An HTML GET starts authorization code login with a random one-use state cookie, five-minute server-side state and S256 PKCE. The callback validates and consumes state, exchanges the code and requests UserInfo. The subject comes from that trusted response. Tokens stay on the server. Missing scopes deny access. The router expands $XSAPPNAME only with a configured application name.
* The session cookie is Secure, HttpOnly and SameSite=Lax. A separate JSESSIONID tells Cloud Foundry to establish affinity before the callback. Gorouter supplies its own affinity cookie. A session is local to one process. A restart or failed instance requires a fresh login. Affinity is not session replication.
* Refresh is serialized per browser session within 30 seconds of expiry. A successful response rotates any supplied refresh token and scopes. The one-hour session deadline does not slide. A failed refresh never authorizes an expired token. Browser logout requires a same-origin POST. The router invalidates local state, cancels associated tunnels and tries the configured revocation endpoint before redirecting. Revocation is best effort.
* [trust.rs](../src/trust.rs) accepts RS256 with a key ID from the trusted provider key set. Key discovery never follows a URL from a token. The key set is cached for five minutes. Rotation to an unknown key can temporarily produce 401 until cache expiry. Verification checks issuer, audience, expiration, subject, issued time and any not-before time. A protected request with a bearer token does not fall back to a cookie if verification fails. Scopes are checked before forwarding.
* POST /logout/backchannel processes form-encoded logout_token. It requires the configured issuer, client audience, expiry, subject, fresh issuance, unique token ID, logout event and no nonce. A supplied session ID must match the provider profile. The replay cache is bounded. This implementation requires subject and expiry and does not implement every optional OIDC variant. Back-channel events apply to the receiving process. Multi-instance deployments need external fan-out or shared state to invalidate all sessions.
* WebSocket handshakes validate the route and browser origin. Authenticated tunnels close on local cancellation or token deadline. Public tunnels have a 24-hour ceiling. Existing tunnels do not automatically migrate on restart.

## Destination and repository flows

[destination.rs](../src/destination.rs) first uses a static destination, then the bound Destination service. A mutex per service prevents concurrent refresh of one client grant. The cache expires 30 seconds before token expiry with a one-hour upper bound. Grants without an expiry are not cached. Anonymous Internet destinations with NoAuthentication can be reused for 30 seconds. User-dependent targets, exchanged tokens, credentials and proxy clients are never put in that public cache.

Authenticated resolution supplies X-user-token to the bound service. Internet authentication uses the returned Authorization entry. OnPremise targets use the Connectivity proxy with its own client grant. The principal header and optional location header are sent through that proxy. Cookies are isolated by session and destination. Client-supplied Authorization and Cookie are never copied wholesale. The application must enforce its own authorization if it is independently routable.

The HTML5 repository has a separate cached client grant. Only app-runtime bindings are eligible. UI_DIR and HTML5_REPO_URL are local overrides. Binding material is not needed for the public local-file example.

## SaaS lifecycle

[subscriptions.rs](../src/subscriptions.rs) is optional. Configure RS_SUBSCRIPTIONS on an XSUAA-bound provider. Use the existing provisioner or an administrator to approve a host, subscription identifier and descriptor before accepting a callback. Tenant IDs are restricted to ASCII letters, digits and hyphens. No URL, file path, identity provider or destination comes from a callback body.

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

The provider host accepts GET /callback/v1.0/dependencies and PUT or DELETE /callback/v1.0/tenants/{tenantId}. These require a verified access token with the application Callback scope. The dependency list is empty for this implementation. A PUT publishes a generation marker via rename and returns the preapproved URL. A DELETE removes the marker. Each request checks the marker. A changed generation builds a fresh tenant router. For production use a protected shared POSIX volume with atomic rename, outside served directories. Local Cloud Foundry disk is ephemeral. Provision routing, DNS, authentication and service bindings separately. Do not mix RS_TENANTS and RS_SUBSCRIPTIONS.

## Failure boundaries and operations

| Setting | Default | Effect |
|---|---|---|
| BIND_ADDRESS and PORT | 0.0.0.0 and 5000 | Listener |
| RS_MAX_INFLIGHT | 128 | Process-wide concurrency budget, 1 through 65536 |
| RS_RATE_PER_SECOND | 0 | Fixed one-second request window, zero disables rate limiting |
| RS_ACCESS_LOG | false | JSON lines with method, status, trace and span IDs, and time to response headers |
| RS_METRICS_TOKEN | unset | Enables bearer-protected Prometheus text at /-/metrics with a minimum 32-character secret |

Health and metrics bypass admission. Keep them behind an appropriate ingress. Export request, rejection, server-error and active-request metrics. Traceparent is validated or generated and propagated to HTTP backends. Timing ends at headers, so long transfers need additional downstream telemetry. This is trace context propagation, without an OTLP exporter.

Watch 401 and 403 rates after identity changes, 429 and 503 for admission pressure, and 502 for upstream failures. Correlate by trace ID. Test rollbacks with the same descriptor and bindings. Preserve a working droplet or release artifact. Rolling updates require spare instance capacity. An operator must budget for clients to sign in again when their instance is retired.
