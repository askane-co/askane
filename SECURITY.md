# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `0.21.x` | Yes |
| `0.20.x` | Yes |
| `<= 0.19.x` | No |

## Security Model & Scope

Askane implements an **in-process capability sandbox** (`default-deny` outside the script directory and without network, multi-channel audio, env, clipboard, global input, `process`, or `mem` permissions) plus optional OS-level worker isolation (`--os-sandbox`: Windows Low Integrity Restricted Token + nested Job Object, Linux `no_new_privs` + `RLIMIT_*`).

Review [SECURITY_AUDIT.md](SECURITY_AUDIT.md) and [TERMS.md](TERMS.md) for the complete threat model and boundaries:

- **In Scope:**
  - Sandbox privilege escapes and policy attenuation bypasses (`sandbox { ... }`, closure policy capture, internal hooks/methods).
  - Filesystem path traversal, Windows reserved device names, and symlink / NTFS junction escapes under default or allowlisted path policies.
  - SSRF private/loopback IP bypasses, DNS rebinding / redirect bypasses, IP pinning issues, or TLS verification bugs under `net`, `http`, `ws`, and Linux OpenSSL HAL.
  - `.askc` bytecode verification bypasses, `ASKANE-PAK` (`--bundle` / `--bundle-mode=hermetic`) integrity bypasses, and handle spoofing.
  - Memory-safety bugs in `unsafe` platform/GUI/audio/mem code, Rust panics, or unbounded OOM/stack-overflow crashes on untrusted `.ask` or media/scene assets.
- **Out of Scope:**
  - Actions explicitly authorized by `--unsafe`, `ASKANE_ENABLE_UNSAFE_MEM=1` (`mem` module), or wildcard/broad user-supplied `--allow-*` flags.
  - OS-level kernel/hardware side channels, host privilege misconfigurations, or running untrusted binaries/scripts without OS isolation (VM/container).
  - Absence of third-party Authenticode/X.509 code signing on self-packaged `ASKANE-PAK` archives (`ASKANE-PAK` provides SHA-256 integrity hashing, not CA identity attestation).

## Reporting a Vulnerability

Please do **not** open public GitHub issues, pull requests, or discussions for unpatched security vulnerabilities or sandbox escapes.

Report vulnerabilities privately via GitHub Security Advisories:
- https://github.com/askane-co/askane/security/advisories/new

Please include:
1. Askane version (`askane --version`) and OS/architecture.
2. Minimal `.ask` snippet, asset file, or CLI invocation demonstrating the issue.
3. Observed vs expected behavior and realistic security impact.

We acknowledge and triage reports as quickly as possible and ask for reasonable coordinated disclosure before public write-ups so fixes can ship safely. Askane collects zero telemetry or user data during normal use or report triage.
