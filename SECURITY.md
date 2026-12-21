# Security policy

This project is experimental. Use the latest tagged release for testing. There is no long-term support commitment or independent security certification.

Report suspected vulnerabilities privately through [GitHub private vulnerability reporting](https://github.com/sleibach/rs-approuter/security/advisories/new). If the form is unavailable, contact the maintainer privately through the contact information on the [maintainer profile](https://github.com/sleibach). Please keep reproduction details out of public issues.

Include the version, impact, deployment model and a minimal reproduction with synthetic data. Remove credentials, tokens, cookies, service bindings, tenant identifiers and private URLs. Test only systems you control.

Before exposing a deployment, read [the operational boundaries](docs/INTERNALS.md). Protect upstream services independently, keep credentials outside the web root and limit ingress to trusted hosts. The quickstart serves a public static page.
