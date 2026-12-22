# Security policy

## Supported versions

| Version | Supported |
|---|---|
| The latest 0.x minor release | Yes |
| Anything older | No |

While Curlew is 0.x, fixes go into the latest minor release only.

## Reporting a vulnerability

Report it privately through GitHub's private vulnerability reporting: the repository's **Security** tab, then
**Report a vulnerability**. Please don't open a public issue, and don't send it by email.

You'll get a first reply within 7 days. Please include:

- the Curlew version (`curlew --version`) and how it is reached (`bind`, `[sign_in]`, `[agents] require_token`);
- what an attacker needs to start with (network reach, a token, a backend they control);
- steps or a proof of concept, and what you expected instead.

## Disclosure

Once a fix is released, a GitHub security advisory describes the problem and the fixed version, and credits the
reporter unless they ask not to be named.

What Curlew trusts, listens on and calls, and what an attacker who controls an input can do, is in the
[security model](docs/security-model.md).
