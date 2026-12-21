# Router verification

## Results on 21 December 2026

Rust 1.100.1 and cargo-llvm-cov 0.9.4 passed 30 tests on macOS. All ten source modules, including main.rs, are in the default report. Inline unit tests contribute to the totals. There are no custom source exclusions.

| Metric | Covered | Total | Percent |
|---|---:|---:|---:|
| Lines | 1,970 | 1,970 | 100% |
| Functions | 183 | 183 | 100% |
| LLVM regions | 2,255 | 2,428 | 92.87% |

CI requires 100% line and function coverage. Branch coverage was not measured. Regions distinguish individual expressions, including propagated errors. These metrics do not establish full compatibility or security.

## Integration evidence

* **Service bindings.** Dedicated XSUAA, IAS, Destination, Connectivity and SaaS Registry instances were provisioned in an isolated Cloud Foundry space. Both a local hybrid router and the deployed applications accepted live client credentials JWTs and returned 401 for missing and malformed tokens. XSUAA rejected an access token issued for Destination. Both providers returned 403 when a required scope was absent. The login probes validated the authorization redirects.
* **Cloud Foundry.** The two-instance XSUAA app returned an affinity cookie. Six new HTTP connections reused a CSRF token. A private and a public catalog request retrieved Bookshop data via the bound Destination. The SaaS Registry returned 200 for a read of subscriptions. Unsigned and unprivileged callback attempts returned 401 and 403. The Connectivity service issued its own grant.
* **Fiori.** After a rolling deployment, the Bookshop list report, search, object page, synopsis and live stock checks passed. The UI was loaded from the HTML5 repository.
* **Reference comparison.** 24 of 24 probes matched @sap/approuter 23.5.0 using the same loopback upstream. Inputs cover seven HTTP methods, status codes, ETag handling, encoded paths, duplicate query keys and a missing route. See [the exact assertions](e2e/parity.mjs). No authenticated SAP reference comparison was performed.
* **Load and recovery.** On this Mac the release binary served a 64 KiB local response with a 10 ms backend delay at concurrency 32. In 60 seconds before disruption it completed 133,530 requests with 17.63 ms p95. During one second of forced disconnects all 14,292 requests received the expected 502. The following 60 seconds completed 128,870 requests with 18.65 ms p95. Peak sampled process RSS was 33.36 MiB. This checks recovery on one machine. It does not characterize production capacity or high availability.
* **Dependency checks.** cargo audit and npm audit passed for the locked dependencies. The JS harness pins an updated ws dependency. An independent security review remains outstanding.

[Reproduce the lab](e2e/README.md) · [Request lifecycle](docs/INTERNALS.md)

## Original 20 capability areas

This table describes implementation boundaries. The listed boundaries remain material for production use.

| Capability | Implementation and boundaries |
|---|---|
| Welcome file and legacy redirects | Configurable local paths |
| Local UI file serving | localDir and UI_DIR with canonical path checks |
| HTML5 repository content | app-runtime binding, local directory or explicit endpoint |
| Repository OAuth | In-memory client credentials token cache |
| Destination lookup | Static and bound Destination service lookup, first binding only |
| Backend HTTP proxy | Seven methods, selected headers, streaming with 16 MiB per body |
| Routing and method rules | Ordered regex matches and explicit method lists |
| xs-app.json configuration and rewriting | Subset using Rust regexes, numeric captures and path-only matching |
| Interactive login | Bound IAS and XSUAA, live token verification and redirect tests, local browser-flow fixtures |
| Sessions and backend cookies | Per-process sessions, verified CF affinity, per-destination cookie jars. No replication |
| Scope and role authorization | Granted scopes and $XSAPPNAME. No role collection expansion |
| User token propagation and exchange | Explicit static forwarding and Destination service token exchange |
| CSRF | Fetch, validate, reuse and expiration, with separate authenticated session state |
| Central logout | Local invalidation, provider redirect, optional revocation and signed back-channel events. No cluster-wide fan-out |
| On-premise connectivity | Live service grant. Proxy, location and principal headers tested with a mock backend |
| Tenant routing and SaaS onboarding | Host dispatch, signed callback authorization and persisted markers. No live subscriber lifecycle |
| WebSockets | HTTP/1.1 upgrade and bidirectional tunnel |
| CORS and response headers | Exact origins, preflight allowlists, configured headers |
| Extension hooks | Rust before and after hooks with early responses. No Node plug-in compatibility |
| User API and session endpoints | UserInfo, scopes, refresh lock and rotation. Refresh and revocation tested with fixtures |

The [process suite](tests/process.rs) launches the executable and local services. The [router suite](tests/router.rs) covers path and method selection, policy controls, subscription lifecycle and proxy limits. Unit tests cover session capacity, expiry, binding selection and URL confinement.
