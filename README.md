# FSC

**Direct runners for AI tools. One executable, concurrent commands, resumable uploads.**

[![CI](https://github.com/soarbyte/fsc/actions/workflows/ci.yml/badge.svg)](https://github.com/soarbyte/fsc/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/soarbyte/fsc)](https://github.com/soarbyte/fsc/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)

[Install](#install) · [Quickstart](#quickstart) · [Protocol](PROTOCOL.md) · [فارسی](README.fa.md)

## What is FSC?

FSC connects an AI tool to a runner you start inside an existing terminal. The runner executes commands with that user's permissions, streams output and transfers files. No SSH service or separate relay is required.

```sh
fsc runner create --name deploy --domain wss://runner.example.com --daemon
fsc connect --link 'fsc://runner.example.com/deploy/TOKEN' --exec 'pwd'
```

- **Concurrent commands:** independent request IDs, stdout/stderr streams, timeouts and cancellation.
- **Resumable tus uploads:** continue after a network interruption, including a partial PATCH.
- **Selectable transports:** WSS, raw TLS/TCP, TCP and QUIC over UDP.
- **Named runners:** create, list, stop, start and remove. Set a TTL or keep a runner active until stopped.
- **Native platforms:** Linux, macOS and Windows, with x64 and arm64 release archives.
- **AI-friendly CLI:** NDJSON input/output, repeatable `--exec` and file transfer commands.

## Install

Linux / macOS:

```sh
curl -fsSL https://raw.githubusercontent.com/soarbyte/fsc/main/install.sh | sh
```

Windows — PowerShell:

```powershell
irm https://raw.githubusercontent.com/soarbyte/fsc/main/install.ps1 | iex
```

From Command Prompt:

```bat
powershell -NoProfile -Command "irm https://raw.githubusercontent.com/soarbyte/fsc/main/install.ps1 | iex"
```

The installers detect the OS/CPU, verify the release archive's SHA-256 checksum and install for the current user without administrator access. The Bash installer updates supported shell profiles; the PowerShell installer updates the user PATH. Open a new terminal if needed.

| Platform | Architectures | Default executable |
|---|---|---|
| Linux | x64, arm64 | `~/.fsc/bin/fsc` |
| macOS | Intel, Apple Silicon | `~/.fsc/bin/fsc` |
| Windows | x64, arm64 | `%LOCALAPPDATA%\fsc\bin\fsc.exe` |

Linux archives use musl. The Windows installer supports Windows PowerShell 5.1 and PowerShell 7+. Download archives and `SHA256SUMS` manually from [Releases](https://github.com/soarbyte/fsc/releases).

Install a specific version:

```sh
curl -fsSL https://raw.githubusercontent.com/soarbyte/fsc/main/install.sh | sh -s -- v0.1.0
```

```powershell
$env:FSC_VERSION = 'v0.1.0'; irm https://raw.githubusercontent.com/soarbyte/fsc/main/install.ps1 | iex
```

Set `FSC_INSTALL` for a custom directory and `FSC_NO_MODIFY_PATH=1` to leave profiles/PATH untouched. Re-run the installer to upgrade; stop running FSC processes first on Windows so `fsc.exe` can be replaced.

On shared hosting, `/tmp` may prohibit execution. The Unix installer only downloads and extracts there; it validates the binary from a staging file in the installation's `bin` directory before replacing an existing executable. If execution is denied in that destination too, ask the hosting provider which installation directory is permitted.

Build from source with the current stable Rust toolchain:

```sh
cargo install --git https://github.com/soarbyte/fsc --tag v0.1.0 --locked
```

## Quickstart

Start a runner behind your existing TLS web server:

```sh
fsc runner create \
  --name deploy \
  --port 30653 \
  --domain wss://runner.example.com \
  --ttl 300 \
  --daemon
```

PowerShell equivalent:

```powershell
fsc runner create --name deploy --port 30653 --domain wss://runner.example.com --ttl 300 --daemon
```

The command prints a secret link:

```text
fsc://runner.example.com/deploy/64_CHARACTER_TOKEN
```

`--port` is the internal listener port; `--domain` is the public origin. WSS with a domain defaults to a loopback listener and your existing web server terminates TLS. Forward `/v1/` and `/tus/` to the runner; see the [Nginx example](examples/nginx.conf). FSC does not configure DNS, routing or your web server.

Without a domain, the link contains an IP and the listener port. Set `--host` for an explicit public IP/hostname behind NAT. Direct encrypted connections require `--tls-cert` and `--tls-key`.

Connect and run commands concurrently:

```sh
fsc connect --link 'fsc://runner.example.com/deploy/TOKEN' --exec 'pwd' --exec 'ls -la'
```

For a Windows runner:

```powershell
fsc connect --link 'fsc://runner.example.com/deploy/TOKEN' --exec 'Get-Location' --exec 'Get-ChildItem'
```

Use `--link-file ./runner.link` or `FSC_LINK` to keep the link out of process arguments. Connection links grant access to the runner user's shell; keep them private.

## Manage runners

```sh
fsc runner list
fsc runner list --json
fsc runner stop --name deploy
fsc runner start --name deploy
fsc runner start --name deploy --foreground
fsc runner remove --name deploy
```

Omit `--ttl` for an unlimited lifetime. An explicit TTL is measured in seconds from listener readiness. `--daemon` detaches the process; it does not install a boot service.

`start` loads saved settings and prints a fresh link. `remove` stops the runner and deletes its registration while retaining completed user files. Stop requests authenticate to the running instance's loopback control channel; a PID from disk is not used to select a process to kill.

State defaults to `$XDG_STATE_HOME/fsc` or `~/.local/state/fsc` on Unix and `%LOCALAPPDATA%\fsc` on Windows. Set `FSC_STATE_DIR` or the global `--state-dir` option to change it. Unix state directories require `0700`; Windows inherits its user-directory permissions.

## Uploads and downloads

```sh
fsc connect --link-file ./runner.link \
  --upload ./build.tar --to build.tar --resume-state ./build.resume.json

fsc connect --link-file ./runner.link --download build.tar --output ./copy.tar
```

After an upload interruption, repeat the same command. FSC asks the server for its offset with HEAD and continues with PATCH. It preserves a local resume record after an interrupted client exits; the default is `<source>.fsc-resume.json`. The record contains file identity and the upload URL, not the connection token.

Uploads use 4 MiB PATCH requests and bounded memory. Whole-file SHA-256 is checked before success is reported. Final verification continues if the HTTP connection drops. Destination directories must exist; existing files are not overwritten.

Resume works while the same runner process remains active. Stop, expiry or restart ends unfinished tus resources. Persistent uploads across runner restarts, resumable downloads and interactive PTY sessions are not included in v0.1.0.

## Transports

Select `--transport` or its alias `--protocol`. The link records the choice; `connect` selects it automatically.

| Mode | Commands and downloads | tus uploads |
|---|---|---|
| `wss` (default) | WebSocket over TLS | HTTPS |
| `tls` | FSC frames over TLS/TCP | HTTPS on the same numeric port |
| `tcp` | FSC frames over plaintext TCP | HTTP on the same numeric port |
| `udp` | QUIC over UDP | HTTPS/TCP on the same numeric port |

```sh
fsc runner create --name local --transport tcp --bind 127.0.0.1 --daemon

fsc runner create --name direct --transport tls --host 203.0.113.10 \
  --tls-cert cert.pem --tls-key key.pem --daemon

fsc runner create --name quic --transport udp --host 203.0.113.10 \
  --tls-cert cert.pem --tls-key key.pem --daemon
```

`udp` uses reliable QUIC, not raw unreliable datagrams or HTTP/3. v0.1.0 multiplexes requests on one bidirectional QUIC stream. QUIC mode needs both UDP and TCP reachability for the selected numeric port. Other domain schemes must match their mode: `tls://`, `tcp://` or `udp://`.

Public plaintext TCP requires `--allow-insecure` at both ends. Use `--ca-cert ca.pem` for a private CA; certificate and hostname verification remain enabled. `--local-plaintext` is a loopback-only WebSocket development option.

## Tool integration

With no `--exec` or file operation, `connect` reads NDJSON from stdin:

```json
{"op":"exec","id":1,"command":"pwd","timeout_secs":30}
{"op":"exec","id":2,"command":"ls -la"}
{"op":"cancel","id":2}
```

Output identifies each request and separates stdout/stderr. Non-UTF-8 chunks use base64. The CLI exits nonzero when a request fails and waits for submitted requests after stdin closes. Commands with side effects are not replayed after reconnect.

Default limits are **16 commands**, **4 active transfers**, **16 connections**, and **64 GiB per upload**. Change them with `--max-jobs`, `--max-transfers`, `--max-connections` and `--max-upload-bytes`. Output uses 256 KiB chunks and bounded queues. Uploads use separate HTTP connections.

A local macOS/arm64 release-build run transferred 128 MiB at **178 MiB/s upload** and **469 MiB/s download** over loopback TCP, with matching hashes. These are local measurements, not hosting throughput guarantees. Reproduce with `python3 scripts/bench.py --binary ./target/release/fsc --size-mib 128`.

## Development

```sh
git clone https://github.com/soarbyte/fsc.git
cd fsc
cargo build --release --locked
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
```

Use `develop` for ongoing work and `main` for releases. Version tags build x64/arm64 archives for all three operating systems before publishing with checksums. macOS arm64 is cross-compiled on a GitHub Intel runner to avoid Apple Silicon runner queues; the workflow tests the shared macOS code on Intel and verifies the ARM Mach-O architecture. Unix TLS tests require OpenSSL. Windows tests cover PowerShell commands, process-tree cancellation, lifecycle operations and file transfers. Installer tests use local fixtures without network; Windows PATH changes are restored after testing.

```sh
fsc --help
fsc runner --help
fsc runner create --help
fsc connect --help
```

FSC runs with the existing user's permissions. `--root` is a working directory and transfer base, not a shell sandbox. Unix commands use `/bin/sh -c`; Windows commands use noninteractive Windows PowerShell without profiles. Cancellation uses Unix process groups or Windows Job Objects.

Read the [protocol specification](PROTOCOL.md), [Persian guide](README.fa.md) and [MIT license](LICENSE).
