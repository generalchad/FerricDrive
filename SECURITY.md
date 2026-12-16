# Security policy

## Supported versions

FerricDrive is pre-1.0. Only the latest release receives security fixes.

| Version | Supported |
| --- | --- |
| Latest release | Yes |
| Older releases | No |

## Reporting a vulnerability

Do not open a public issue, discussion, or pull request for a security problem.
Use [GitHub Security Advisories](https://github.com/generalchad/FerricDrive/security/advisories/new)
to report it privately.

Include, where available:

- the release/build version, Linux distribution, and desktop environment;
- the affected component and configuration;
- the impact and required attacker capabilities;
- reproduction steps or a non-destructive proof of concept;
- any suggested mitigation.

Do not include tokens, real file contents, or private account identifiers.

## Response

Maintainers aim to acknowledge a report within 7 days and provide an assessment
or next-step plan within 30 days. Please allow a reasonable coordinated
disclosure window, normally up to 90 days.

## Scope

Areas of particular interest include:

- OAuth, token storage, PKCE, browser/device-code flows, and Graph requests;
- FUSE path and symlink handling, permissions, xattrs, unmount, and cache data;
- upload/delete conflict handling and preservation of unsent local edits;
- SQLite parsing, migration, concurrency, and recovery;
- D-Bus exposure on the session bus;
- install scripts, release artifacts, desktop files, and dependency supply
  chain.

Issues requiring code execution as the same local user, or defects in OneDrive,
Microsoft Graph, Linux, or third-party dependencies, are generally upstream
issues unless FerricDrive turns them into an additional impact.

## Privacy and credentials

FerricDrive talks to Microsoft Graph to synchronize the configured account. The
access and refresh tokens are stored in the user's
`onedrive-linux/tokens.json` configuration directory and are written with
restrictive permissions. The repository does not include analytics or
telemetry. Unexpected network destinations, credential disclosure, or file
content appearing in logs are security bugs.
