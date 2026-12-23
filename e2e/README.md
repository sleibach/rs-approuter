# SAP integration lab

The [manifest template](cf/manifest.yml) uses reserved example domains. The lab uses fixed service and application names. Work in a dedicated space. Keep secrets out of the repository.

## Local reference and outage test

Run from the repository root with Node 24 and Rust installed.

```sh
cargo build --release --locked
npm ci --prefix e2e --ignore-scripts
npm audit --prefix e2e --audit-level=high
node e2e/parity.mjs
SOAK_SECONDS=120 node e2e/soak.mjs
```

- Reference router — `@sap/approuter` 23.5.0, installed only for tests.
- [Test dependency overrides](package.json) — `ws` 8.x and Axios 1.23.0. Remove each override once the reference router pins a patched version and the audit and compatibility checks pass.

The script starts two child processes, compares status, ETag and payloads against a shared HTTP backend, and closes them. A missing path is compared by status only. The outage test drives a 64 KiB response at concurrency 32, stops responding for one second by closing upstream sockets, verifies 502, then resumes. Its reported throughput and RSS are local process observations.

## Provision a fresh space

Choose a unique application name and two routes on your own CF domain. The catalog host must serve the public Bookshop collection at /odata/v4/browse/Books. Replace the illustrative hosts below. The renderer writes local files into the ignored target/cf directory. Confirm the target with cf target. Use an account authorized to create service instances and applications. Create the XSUAA instance first and wait for it to succeed before registering SaaS.

```sh
python3 e2e/configure.py --app-name my-router-lab \
  --xsuaa-host login.my-domain.example --ias-host identity.my-domain.example \
  --catalog-host books.my-domain.example
cf target
cf create-service xsuaa application rs-router-test-xsuaa -c target/cf/xs-security.json
cf create-service identity application rs-router-test-ias -c target/cf/identity.json
cf create-service destination lite rs-router-test-destination -c target/cf/destination.json
cf create-service connectivity lite rs-router-test-connectivity
cf services
cf create-service saas-registry application rs-router-test-saas -c target/cf/saas.json
```

Build on a host with a musl linker and C compiler for x86_64-unknown-linux-musl. On macOS supply the appropriate cross linker and C compiler through Cargo and cc-rs. The shell script expects the target to be installed. The two apps share a binary and use independent descriptors and credentials.

```sh
rustup target add x86_64-unknown-linux-musl
bash e2e/stage.sh
cf push -f target/cf/manifest.yml
cf apps
```

For later rolling deploys select one application per command.

```sh
cf push rs-approuter-e2e -f target/cf/manifest.yml --strategy rolling
cf push rs-approuter-ias-e2e -f target/cf/manifest.yml --strategy rolling
```

## Verify with live bindings

Use Python 3 and an authenticated CF CLI with read access to these app environments. The helper loads VCAP_SERVICES over the CLI and keeps credentials and grants in memory. Do not enable CF_TRACE or dump the environment. The lab tests do not need service keys. The hybrid listener uses a random loopback port and an explicit Host header. Its HTML login probe checks the authorization redirect only. Interactive sign-in uses the deployed URL.

```sh
cargo build --locked
python3 e2e/live.py hybrid
python3 e2e/live.py cloud
```

Both modes validate provider-specific grants, protected and public requests, scope denial, unauthorized callbacks, SaaS Registry reads, Connectivity client credentials and Destination retrieval. Cloud mode also checks the stickiness cookie and CSRF reuse on fresh HTTP connections. The XSUAA app uses two instances. The IAS app uses one.

For a signed-in browser test, visit /user/currentUser on each lab origin. Expect a redirect through the designated identity provider and a subject after login. Use a user with no CatalogReader scope to verify /restricted returns 403. Sign out via same-origin POST /logout and check that an API GET without a bearer token returns 401.

## Limits

The lab enables the provisioning endpoints with no approved customer tenant. The subscription-list probe is read-only. Successful subscription callbacks are tested offline with a signed issuer and a temporary directory. Add a dedicated approved subscriber, its route and persistent shared storage before testing an actual subscription lifecycle. Positive on-premise tests require an administrator-approved virtual destination mapped by Cloud Connector. A successful Connectivity grant alone does not demonstrate principal propagation.
