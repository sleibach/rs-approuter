# Local proxy comparison

Each value is the median of four two-second runs per router, including the first run. A Node 24.22.3 client issued 32 concurrent requests and verified every response against a 1 KiB HTTP backend. Client and backend shared an event loop on the same Mac. Each router ran in a separate process with backend connection reuse enabled. Rust used a release build with one Tokio worker. SAP used @sap/approuter 23.5.0. RSS was sampled at the end of each run.

| Backend delay | Router | Requests/s | p95 round trip | Process RSS |
|---|---|---:|---:|---:|
| None | SAP | 6,648 | 7.96 ms | 313.8 MiB |
| None | Rust | 35,179 | 1.29 ms | 8.8 MiB |
| 50 ms | SAP | 592.5 | 61.00 ms | 208.3 MiB |
| 50 ms | Rust | 598 | 55.34 ms | 8.5 MiB |

The public GET route rewrites a path and forwards a fixed body. The initial local SAP run without explicit connection reuse exhausted ephemeral ports and was excluded. The short runs include runtime and garbage collection variability. Throughput is per process. CPU time was not measured. These numbers cannot predict Cloud Foundry quota savings or performance with TLS, SSO, tenant resolution, large payloads or real database workloads. The routers differ in feature breadth.

For a fleet pilot, compare memory quota at peak, CPU seconds per million successful requests, p95 and p99 at equal load, error rate and cost per million requests. Require the application's identity and routing features before migrating.

## Reproduce

Install the SAP package separately, then provide its entry point. Ports 15971 and 15972 must be free. Run on a trusted development machine.

```sh
cargo build --release --locked
node bench.mjs /path/to/node_modules/@sap/approuter/approuter.js
DELAY_MS=50 node bench.mjs /path/to/node_modules/@sap/approuter/approuter.js
```
