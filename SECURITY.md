# Security policy

## Supported versions

Security fixes go to the newest release of the current major version. They ship as its next
release (a patch, or the next minor if one is due), never as a fix for an older minor: any 2.x
release upgrades to the newest 2.x without breaking what works (see
[stability](docs/stability.md)), so staying up to date within a major is the way to get fixes.
When a new major version comes out (3.0.0), the newest minor of the previous major keeps getting
security fixes for three months, to give time for the upgrade. There are no long-term support
releases. Upgrade to the newest release before reporting, if you can.

| Version | Supported |
|---|---|
| 2.8.x | ✅ |
| 2.7.x and older | ❌ |

2.6 ended on December 15, 2026, when this policy replaced the one that supported each minor for
three months after the next; 2.5 and 2.4 had ended on December 12, 2026. 2.7 ended with the
release of 2.8.0, on December 20, 2026. The fixes of GHSA-r642-rwxx-37wj are in 2.8.0, 2.7.5 and
2.6.3.

When a release starts a new line, the table above is updated in the same release, and so is
`packaging/supported-lines.txt`, which decides the versions the apt and dnf repositories keep
(CI checks the two agree).

## Reporting a vulnerability

**Please don't open a public issue for a security problem.** Report it privately through GitHub:
**Security → Report a vulnerability** on this repository (see GitHub's guide to
[privately reporting a security vulnerability](https://docs.github.com/en/code-security/security-advisories/guidance-on-reporting-and-writing-information-about-vulnerabilities/privately-reporting-a-security-vulnerability)).

Please include:

- the version, and how slonbase is deployed;
- the steps to reproduce, or a proof of concept;
- the impact as you see it.

You'll get an answer within 7 days. Once the problem is confirmed, a fix is released as soon as
possible, and published together with a GitHub security advisory that credits you (unless you'd
rather not be named). Please give us a reasonable time to fix the problem before you disclose it.

## Published advisories

- [GHSA-5v5f-8hgq-c9v2](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-5v5f-8hgq-c9v2): API rules that compare with a missing value can grant access
  (Critical). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-2qxc-jxqr-694g](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-2qxc-jxqr-694g): records handled in JavaScript hooks and routes don't respect hidden fields and email visibility
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-3m26-w86p-9v47](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-3m26-w86p-9v47): nested function calls in a filter can stop slonbase or PostgreSQL
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-85w5-c2xf-6939](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-85w5-c2xf-6939): one record with an empty relation can make an auth collection unreadable for signed-in users
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-fggq-3rxg-c552](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-fggq-3rxg-c552): checks made in JavaScript hooks can be passed or ignored
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-j7h9-jqqq-wwvg](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-j7h9-jqqq-wwvg): deeply nested data parsed in a JavaScript hook ends the server process
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-jwp9-g527-hvc8](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-jwp9-g527-hvc8): slow request bodies can block all uploads, upserts, batches and imports
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-mh8f-7jw7-jfx6](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-mh8f-7jw7-jfx6): a project whose hooks fail to load can be served without them
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-wp3c-qqfw-xj43](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-wp3c-qqfw-xj43): an instance can go on applying old access rules after a change made on another instance
  (High). Affects 2.8.1 and earlier; fixed in 2.8.2.
- [GHSA-r642-rwxx-37wj](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-r642-rwxx-37wj): users could get past access rules, write hidden fields and keep access to a recovered account
  (Critical). Affects 2.6.2 and earlier, 2.7.0 to 2.7.4 and 2.8.0-rc.1; fixed in 2.6.3, 2.7.5,
  2.8.0-rc.2 and 2.8.0.
- [GHSA-8g53-r6rc-fm83](https://github.com/ayeshrodz/slonbase/security/advisories/GHSA-8g53-r6rc-fm83): a restricted dashboard role or API key could escalate to owner or read secrets
  (CVSS 8.1, High). Affects 2.3.1 and earlier; fixed in 2.4.0.

All advisories are listed on the repository's
[Security page](https://github.com/ayeshrodz/slonbase/security/advisories).

## Scope

In scope: the slonbase server, the dashboard, the packages and the Docker image.

Out of scope:

- what a superuser can do by design: the SQL console runs any SQL with the database role's
  privileges, and JavaScript hooks run with the server's;
- problems that need a misconfiguration the documentation warns against, such as trusted proxy
  headers on a server reachable without the proxy;
- denial of service through sheer request volume. Rate limits are available for that.

## Independent review

Reviews of slonbase's security are very welcome, from a quick look at one area to a full
audit. The [threat model](docs/security.md) says what slonbase protects, what it trusts and
where the boundaries are, which is a good place to start. The parts most worth a challenge:

- authorization across list, view, filters, `expand`, files, realtime and batch
  (`src/records/access.rs`, `src/filter/`, checked by `tests/authz_matrix.rs`);
- tokens and their revocation (`src/auth.rs`);
- rate limits and the sign-in lockout with several instances (`src/guard.rs`);
- file serving and uploads (`src/records/files.rs`, `src/storage.rs`).

Findings go through the private report above. Each confirmed one is fixed with a test that keeps
it fixed, listed in the [security reviews](docs/security-review.md), and credited to you.

For hardening advice, see the [security checklist](docs/deployment.md#security-checklist).
