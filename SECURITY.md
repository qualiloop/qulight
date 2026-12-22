# Security policy

Qulight Observability stores prompts, model outputs and tool data, which often hold
sensitive information. We treat security reports as a priority.

## Supported versions

Until 1.0, only the latest release gets security fixes.

## Reporting a vulnerability

Please do not open a public issue, pull request or discussion for a security problem.

Report it privately through GitHub: open the repository's **Security** tab and choose
**Report a vulnerability**. Include:

- the affected version or commit,
- what an attacker can do and under which setup,
- steps or a proof of concept to reproduce it.

What to expect:

- We confirm we got the report within 3 working days.
- We send a first assessment within 10 working days.
- We agree a disclosure date with you. The default is 90 days after the report, or sooner
  once a fixed release is out.
- We credit you in the advisory unless you ask us not to.

## Scope

In scope: the `qulight` binary, its HTTP and OTLP endpoints, the storage format, the
`qulight hook` command, release artifacts and container images built from this repository.

Out of scope: problems that need an attacker who already controls the host or the data
directory, and reports from automated scanners without a working impact.

## Cryptography

[docs/security/cryptography.md](docs/security/cryptography.md) lists every algorithm
Qulight Observability uses, where, and its post-quantum status. TLS connections Qulight
makes, and those it takes when `qulight serve` has a certificate, use hybrid post-quantum
key exchange (X25519MLKEM768) with peers that support it.

## Dependencies

Every change runs `cargo deny` in CI, which checks dependencies against the RustSec advisory
database, allowed licences and allowed sources.
