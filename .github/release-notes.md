FSC's first release: direct remote runners for AI tools, distributed as a single native executable.

- Named runners: create, list, start, stop and remove; optional TTL or unlimited lifetime.
- WSS, raw TLS/TCP, plaintext TCP, and QUIC over UDP.
- Concurrent commands, streamed stdout/stderr, cancellation and verified downloads.
- Resumable tus uploads, including interruption inside a PATCH request.
- Linux and macOS x64/arm64 binaries; Windows x64/arm64 binaries with native PowerShell execution.
- Bash and PowerShell installers with SHA-256 release verification and user-level installation.

Linux / macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/soarbyte/fsc/main/install.sh | sh
```

Windows PowerShell:

```powershell
irm https://raw.githubusercontent.com/soarbyte/fsc/main/install.ps1 | iex
```

All archives are listed in `SHA256SUMS`. See the README for runner setup, TLS certificates and proxy configuration. tus uploads use HTTP(S)/TCP in every mode; `udp` selects QUIC for the command/download connection. Resume is supported while the same runner process remains active. PTY sessions and upload persistence across runner restarts are not included in this release.
