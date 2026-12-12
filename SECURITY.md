# Security Policy

MeowCode is a local-first desktop agent. The Agent Server listens only on `127.0.0.1`, and
sessions and credentials stay on the local machine. If you find a security issue, please report
it privately. Do not disclose vulnerability details, exploit code, or real credentials in public
issues, discussions, or the QQ group.

## Supported Versions

| Version | Supported |
| --- | --- |
| 1.7.x (current development line) | Yes |
| Older versions | Best effort for severe issues; please upgrade first |

## Reporting a Vulnerability

Preferred channel: GitHub private vulnerability reporting.

<https://github.com/MuLiuSaMa/MeowCode/security/advisories/new>

If GitHub is unavailable, contact the maintainer through the official website
<https://meowcode.cn> and mark the message as "security". Please include:

- MeowCode version, Windows version, and install method (installer / MSIX / from source);
- Affected component (Agent Server, Electron main process, plugin host, update pipeline, etc.);
- Reproduction steps, impact, and any logs or screenshots that demonstrate the issue;
- Redact tokens, API keys, real session content, and personal paths before sending logs.

## What to Expect

- Best-effort acknowledgment within 7 days, with an initial assessment;
- A remediation plan and timeline after the impact is evaluated;
- Credit in the release notes if you want to be named.

This is a personal open-source project: there is no bug bounty and no 24/7 on-call rotation.
A missed response deadline is not itself a vulnerability.

## In Scope

- Authentication and authorization of the local Agent Server: Bearer token, query token, origin checks;
- Bypasses of the command sandbox, approval flow, or workspace boundary;
- Path traversal, unintended file reads/writes, or unauthorized access to session files;
- Update check/download pipeline and abuse of the update token;
- Credential storage and injection (Electron `safeStorage`, subprocess environment filtering);
- Issues that give the renderer privileges it should not have or expose `serverToken`.

## Out of Scope

- Issues requiring local administrator access, physical access, or an already compromised account;
- Third-party plugins, skills, and MCP servers installed by the user — these are arbitrary code by design;
- The behavior of third-party model providers or third-party marketplace sources;
- Unsupported older versions;
- Social engineering, phishing, and public information gathering.

## Security Model

- The renderer never talks to the server directly and never holds the token; the Electron main
  process forwards requests and injects `Authorization`.
- The Agent Server and the plugin host both listen on `127.0.0.1` and share a random token.
- File writes and command execution require approval by default; `full` mode allows access outside
  the workspace and the user accepts that risk.
- API keys are stored encrypted by the desktop app (Electron `safeStorage`) and used only in the
  server process memory. `run_command` filters sensitive environment variables by default.
- Plugins are executed by jiti inside the Node host without a strong sandbox; installing a
  third-party plugin is equivalent to running its code.

See [`ARCHITECTURE.md`](ARCHITECTURE.md) for the architecture, and
[`meowcode-rs/README.md`](meowcode-rs/README.md) for the Rust server's authentication and process
protocol.
