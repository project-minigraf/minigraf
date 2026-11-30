# Security Policy

## Supported Versions

The latest minor release of the current major line gets all fixes. v2.x gets
all bug fixes, but no new features, until 12 months after v3.0.0 (not a 3.0.0
prerelease) ships. A 3.0.0 prerelease gets fixes in the next prerelease only.
The full policy is in [PHILOSOPHY.md](../PHILOSOPHY.md#support-policy).

| Version | Supported |
| ------- | --------- |
| 3.0.0 prereleases (`-alpha`, `-beta`, `-rcN`) | ✅ Fixes go into the next prerelease; no backports to an earlier prerelease |
| 2.x (latest release)  | ✅ All bug fixes until 12 months after v3.0.0 ships |
| 1.x                   | ❌ |
| 0.x                   | ❌ |

Known bugs in the current release, including data-integrity bugs, are listed in
the pinned [known-issues issue](https://github.com/project-minigraf/minigraf/issues/421).

## Reporting a Vulnerability

Please **do not** open a public GitHub issue for security vulnerabilities.

Use GitHub's private vulnerability reporting instead:

> **[Report a vulnerability](https://github.com/project-minigraf/minigraf/security/advisories/new)**

Include as much of the following as possible:

- A description of the vulnerability and its potential impact
- The affected version(s)
- Steps to reproduce or a minimal proof-of-concept
- Any suggested mitigations, if known

## Response Timeline

This is a solo-maintained project. I will make a best-effort response:

- **Acknowledgement**: within 7 days
- **Assessment**: within 14 days
- **Fix or mitigation**: timeline depends on severity and complexity

If a fix is warranted, it will be released as a patch version of each supported
line (or in the next 3.0.0 prerelease), and a
[GitHub Security Advisory](https://github.com/project-minigraf/minigraf/security/advisories)
will be published.

## Scope

Minigraf is an **embedded, single-file library** with no network surface.
Relevant security concerns include:

- Memory safety issues (e.g. unsound `unsafe` usage)
- Data corruption or loss due to incorrect ACID/WAL behaviour
- Malicious input via the Datalog query parser leading to unexpected behaviour
- File format vulnerabilities that could affect portability or integrity

Out of scope:

- Issues requiring physical access to the machine running the library
- Vulnerabilities in dependencies (report those upstream; we track them via
  `cargo audit` and Dependabot)
- Performance issues that do not have a security impact
