# Contributing

Open an issue describing the behavior and a small example. For security concerns use [private reporting](SECURITY.md). Use synthetic data, reserved example domains and disposable local fixtures. Never include a live binding, customer name or token.

Use the toolchain in [CI](.github/workflows/coverage.yml). Run the [Rust checks](README.md#verification) and [local compatibility tests](e2e/README.md#local-reference-and-outage-test). The default suite uses loopback servers and needs no BTP account.

Each pull request should describe the change, add regression tests, preserve the line and function coverage gates, and document changes to configuration or trust boundaries. Distinguish locally simulated behavior from live-service results. Keep cross-project examples independent of private infrastructure.

Submit only code you have permission to contribute under the [Apache License 2.0](LICENSE).
