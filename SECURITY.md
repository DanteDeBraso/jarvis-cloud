# Security policy

## Reporting a vulnerability

Please do not report security problems in public issues, pull requests or discussions.

Report them privately through GitHub's private vulnerability reporting: open the repository's **Security** tab and choose **Report a vulnerability**, or go to <https://github.com/DanteDeBraso/jarvis-cloud/security/advisories/new>.

A useful report includes:

- the commit or version you tested;
- the steps to reproduce the problem and what an attacker gains;
- the configuration it depends on, such as the registration mode, Google sign-in, NetBird, `JARVIS_T3_ORIGINS` or `JARVIS_WEB_ORIGINS`.

We will confirm that we received the report, keep you informed while we work on a fix, and credit you in the advisory unless you prefer otherwise. Please give us a reasonable time to release a fix before you disclose the problem publicly.

## Supported versions

Only the latest commit on `main` receives security fixes. There are no release branches yet.

## Scope

This policy covers the code in this repository: the Jarvis Cloud service, its Docker image, the compose file and `tools/journal.py`. The [security model](README.md#security-model) in the README describes what the service is meant to protect.

Report problems in [Jarvis Web](https://github.com/DanteDeBraso/jarvis-web) to that repository, and problems in T3 Code, NetBird or other upstream projects to their maintainers.
