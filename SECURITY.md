# Security policy

music-app is a private, single-user music player intended to run on loopback
behind an optional HTTPS reverse proxy and VPN/firewall restriction. It uses
passkey-only authentication and avoids exposing YouTube cookies to the browser.

## Reporting a vulnerability

Please report security issues privately via GitHub Security Advisories on the
repository (`Security` -> `Report a vulnerability`) or by contacting the
maintainer directly. Do not open public issues containing cookie values,
`cookies.txt` contents, session tokens, CSRF tokens, recovery/enrolment codes,
audit logs, or private host/path details.

## Relevant security properties

- Backend refuses non-loopback binds; default origin is localhost.
- WebAuthn passkeys require user verification and resident keys; recovery codes
  are single-use and stored hashed.
- Sessions are in memory, cookie is `__Host-msess` in production; duplicate
  cookies are rejected; state-changing requests require exact Origin,
  Sec-Fetch-Site and CSRF token.
- Strict CSP without inline scripts or third-party origins; cover proxy host
  allow-list and size cap; argv-only subprocess invocation.
- Logs contain request metadata only (method, route template, status, latency).
- Cookie sources: Firefox `cookies.sqlite` is copied to a private temp dir and
  removed; Netscape `cookies.txt` should be mode `0600` (installer tightens it).
- `.gitignore` excludes data, runtime, build output, credentials and cookie
  files; release checks include a secret scan.

See `docs/SECURITY-ARCHITECTURE.md` for the full design and test list.
