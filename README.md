# rs-approuter

A standalone Rust HTTP router for public and authenticated services, local files and SAP HTML5 Application Repository content. Applications supply their own routes and destinations. No CAP runtime is required.

## How it works

1. [Trace a request](docs/REQUEST.md) from route matching to the upstream response.
2. [Follow login and token refresh](docs/INTERNALS.md#identity-and-trust) across browser sessions and API calls.
3. [Inspect destination caches](docs/INTERNALS.md#destination-and-repository-flows) and [tenant state](docs/INTERNALS.md#saas-lifecycle).
4. [Diagnose failures](docs/INTERNALS.md#failure-boundaries-and-operations) with HTTP status codes and process metrics.

[Verification results](COVERAGE.md) · [Hybrid and Cloud Foundry lab](e2e/README.md)

**Experimental, independent community project.** This implements a subset of SAP Approuter behavior. SAP does not maintain or support this project. Check [compatibility and limitations](COVERAGE.md) before adoption.

## Five-minute Cloud Foundry demo

Start with the GitHub CLI, a logged-in Cloud Foundry CLI and a Linux x86-64 space that offers the binary buildpack. The [v0.1.0 prerelease](https://github.com/sleibach/rs-approuter/releases/tag/v0.1.0) includes a compiled binary and one public page. No Rust toolchain, Node.js or service bindings are needed. Use a fresh directory and confirm the target space before pushing.

```sh
cf target
gh release download v0.1.0 --repo sleibach/rs-approuter --pattern 'rs-approuter-v0.1.0-linux-x86_64.tar.gz*'
shasum -a 256 -c rs-approuter-v0.1.0-linux-x86_64.tar.gz.sha256 &&
  mkdir demo && tar -xzf rs-approuter-v0.1.0-linux-x86_64.tar.gz -C demo
app="rs-approuter-demo-$(date +%s)"
cf push "$app" -p demo --random-route -b binary_buildpack -c ./rs-approuter -m 128M -k 128M
```

Open the HTTPS route printed by Cloud Foundry. You should see **rs-approuter is running**. The health endpoint at `/-/health` returns HTTP 200. Remove the demo and its route with `cf delete "$app" -r` in the same shell.

For your own application, replace [the demo configuration](examples/standalone/xs-app.json) with [a proxy route](examples/public.json) and supply the destination described below. Keep credentials outside the deployment directory. See [security](SECURITY.md), [contributing](CONTRIBUTING.md) and [Apache 2.0 licensing](LICENSE).

## Run locally

Start an HTTP backend on port 4004, then run

```sh
export destinations='[{"name":"catalog","url":"http://127.0.0.1:4004"}]'
XS_APP_CONFIG=examples/public.json PORT=5000 cargo run --locked
curl http://127.0.0.1:5000/api/books
```

The example proxies GET and HEAD requests under /api to the catalog backend. The binary listens on all interfaces. The sample is public. Set BIND_ADDRESS=127.0.0.1 for loopback use.

## Configure an application

Ship xs-app.json next to the executable in the working directory or set XS_APP_CONFIG. See [public proxy](examples/public.json) and [Bookshop](examples/bookshop.json). The latter is a consumer example. The router implements a subset of SAP configuration with a few extensions.

* Use authenticationMethod none for public applications. With route authentication, declare authenticationType explicitly on every route. Choose none or the configured identity provider. Unknown route properties, scopes on public routes and public forwarding of credentials fail startup.
* Routes are ordered. The first matching Rust regex source and httpMethods combination wins. Anchor regexes explicitly. Matching uses the encoded path without query parameters. The optional target replaces the full path using numeric captures such as $1. The original query passes through separately. Encoded separators, nested escapes and dot segments are rejected.
* Select one backend per route. A destination names an entry in the destinations JSON array. Base URL paths are retained. SRV_API_URL supplies one srv-api destination when the array is absent. localDir serves files relative to the config directory. The redirect extension and welcomeFile accept same-origin paths. Local, redirect and repository routes allow GET and HEAD only.
* For service html5-apps-repo-rt, bind an app-runtime instance in Cloud Foundry. OAuth client credentials are used only for the repository. UI_DIR maps a single application prefix to a development directory. HTML5_REPO_URL selects an explicit unauthenticated endpoint.
* Destinations default to GET, HEAD, PUT, POST, PATCH, DELETE and OPTIONS. Narrow this list per route. Proxy requests and responses stream with a 16 MiB limit each. The upstream timeout is 30 seconds. Only selected content, OData, conditional and correlation headers pass through. Client authorization, browser cookies and upstream redirects are never relayed directly. Authenticated requests have separate cookie jars per user and destination.
* Destination routes default to csrfProtection true. Fetch a token with X-CSRF-Token set to Fetch on a protected GET or HEAD, then send the returned header and secure cookie on writes. Sessions live in one process for 30 minutes with a limit of 8192 entries. Restarting invalidates them. Signed-in users have independent CSRF state. Only use csrfProtection false on endpoints that do not change state. The Bookshop exempts only its read-only batch POST.
* responseHeaders takes an array of name and value objects. Routes can set cacheControl. CORS rules use uriPattern, optional hostPattern, exact allowedOrigin entries with protocol, host and optional numeric port, allowedMethods, allowedHeaders, exposeHeaders, allowedCredentials and maxAge. See [integration tests](tests/router.rs).
* Embedders can use Config::parse and App::with_extension. The synchronous Extension::before hooks run in order and may return an early response. Entered hooks receive Extension::after in reverse order. Use Axum layers on App::router for asynchronous middleware.

## Identity and sessions

[Secure routes](examples/secure.json) illustrates an authenticated API and user information endpoints. On Cloud Foundry set RS_PROVIDER to xsuaa or ias, set RS_ORIGIN to the external HTTPS origin and bind the matching service. Alternatively, set RS_IDENTITY to a JSON object supplied through secret management. Replace every placeholder before deployment.

```json
{
  "kind": "ias",
  "origin": "https://app.example",
  "authorize": "https://identity.example/authorize",
  "token": "https://identity.example/token",
  "userinfo": "https://identity.example/userinfo",
  "logout": "https://identity.example/logout",
  "clientId": "CLIENT_ID",
  "clientSecret": "CLIENT_SECRET",
  "scope": "openid catalog.read"
}
```

Register /login/callback on the configured origin. The router checks the host and uses authorization code with S256 PKCE, a one-use state cookie and confidential client credentials. An HTML GET starts login. Other anonymous requests to protected routes receive 401. The provider must support HTTP Basic at its token endpoint, return an access token and expires_in, and return a UserInfo profile containing sub. Authorization checks the exact scopes granted in the token response. A scope array accepts any listed scope. The bound provider supplies the trusted issuer and key endpoint for bearer verification. Explicit configuration uses an optional trust object containing issuer and jwks. Role collections are not expanded.

Sessions and pending logins stay in process memory with separate limits of 8192 each. Logins expire in five minutes and sessions last up to one hour or the token lifetime. Use a single instance or sticky routing. Same-origin POST /logout removes the session and redirects to the configured provider logout URL. Logout cancels local session sockets and attempts revocation when configured. Refresh tokens rotate when supplied by the provider. See the [security boundaries](docs/INTERNALS.md#identity-and-trust) before scaling.

## Destinations and tenants

* A static destination with forwardAuthToken true requires a protected route and HTTPS. Plain HTTP token endpoints are permitted only on 127.0.0.1 for tests.
* Names absent from the static destinations list use the first destination binding in VCAP_SERVICES. Lookup sends a client credentials grant and, when available, the session user token. Internet destinations accept NoAuthentication, BasicAuthentication, OAuth2ClientCredentials and OAuth2UserTokenExchange. For OnPremise targets, bind connectivity as well. The router supports NoAuthentication or PrincipalPropagation and an optional CloudConnectorLocationId. Only service-provided authorization headers are used. Service grants and anonymous unauthenticated targets have separate expiry-aware caches.
* Enabling websockets permits HTTP/1.1 WebSocket upgrades on destination GET routes. Browser origins must match the HTTPS host. The router tunnels bytes after the handshake. Enforce session expiry in long-lived backends.
* For host isolation, point RS_TENANTS to a JSON file such as the following. Each key is the exact trusted Host value. Each tenant has its own identity configuration, services in VCAP_SERVICES format, destinations, token cache and session state. Limit ingress to provisioned hosts and keep the file outside any served directory.

```json
{
  "a.example": {
    "config": "examples/public.json",
    "destinations": [{"name": "catalog", "url": "https://a-api.example"}]
  }
}
```

The executable reads this file at startup. Embedders can create Tenants, call subscribe and unsubscribe from a trusted control plane and serve Tenants::router. Unsubscription stops new requests. The optional RS_SUBSCRIPTIONS adapter provides [authenticated SaaS callbacks](docs/INTERNALS.md#saas-lifecycle) and generation markers for an allowlist of hosts.

## Verification

Run the [coverage gate](.github/workflows/coverage.yml) on Linux or macOS with Rust 1.100.1 and Node 24 for the ephemeral test issuer.

```sh
rustup component add llvm-tools-preview
cargo install cargo-llvm-cov --locked --version 0.9.4
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo llvm-cov --locked --fail-under-lines 100 --fail-under-functions 100 --show-missing-lines
```

See [coverage and limitations](COVERAGE.md). The [earlier proxy benchmark](BENCHMARK.md) predates the identity and tenant implementation.
