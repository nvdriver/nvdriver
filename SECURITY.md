# Security Policy

## Reporting a Vulnerability

Please do not open a public issue for a security problem.

Report it privately through GitHub's private vulnerability reporting:
go to the **Security** tab of this repository and click **Report a vulnerability**
(or open https://github.com/nvdriver/nvdriver/security/advisories/new directly).
Your report stays private between you and the maintainers until a fix is ready.

If private vulnerability reporting is unavailable for any reason, reach out to a
maintainer privately instead of posting details in a public issue or PR.

## What to Include

- The affected component (for example, the kernel module, a userspace tool,
  or a build/install script) and how to reproduce the issue.
- What an attacker would need (local access, a specific GPU, a crafted input)
  and what the impact would be.
- A fix or patch, if you have one ready.

## Scope

`nvdriver` is an early-stage, pre-1.0 project under active development on `master` without stable tagged releases yet.

- **Critical / exploitable vulnerabilities:** Report via GitHub Private Vulnerability Reporting above. Full embargoed advisory-fork -> release -> publish coordination will become the standard once tagged releases are cut.
- **Routine bugs & hardening:** While pre-1.0, ordinary bug fixes, bounds checks, and code hardening can be submitted as normal issues or pull requests against `master`.
- Reports against current `master` are what we can act on; older snapshots may already be fixed. Forks and downstream packages (for example the AUR package) are maintained separately, so please report issues affecting them to their own maintainers as well.
