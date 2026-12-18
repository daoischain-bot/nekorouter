# NekoRouter

### Lightweight AI Gateway for Android

[![Build](https://github.com/daoischain-bot/nekorouter/actions/workflows/build.yml/badge.svg)](https://github.com/daoischain-bot/nekorouter/actions/workflows/build.yml)
[![Visual](https://github.com/daoischain-bot/nekorouter/actions/workflows/visual.yml/badge.svg)](https://github.com/daoischain-bot/nekorouter/actions/workflows/visual.yml)
[![Install](https://github.com/daoischain-bot/nekorouter/actions/workflows/install.yml/badge.svg)](https://github.com/daoischain-bot/nekorouter/actions/workflows/install.yml)
[![Version](https://img.shields.io/badge/version-0.1.0-blue)](https://github.com/daoischain-bot/nekorouter)
[![Platform](https://img.shields.io/badge/platform-Termux%20ARM64-green)](https://termux.dev/)
[![Language](https://img.shields.io/badge/language-Rust-orange)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/license-MIT-lightgrey)](LICENSE)

NekoRouter is a lightweight AI gateway built with Rust for Android
devices running Termux on ARM64 (`aarch64-linux-android`). Add your own
custom providers and reach them all through a single local API, so your
AI applications use one endpoint while you manage API keys and model
routing in one place.

Organize API keys into pools, create model fallback chains, and manage
everything through a mobile-friendly dashboard. Configuration and
application data are stored locally in SQLite. Only custom providers
that you add are shown and enabled.

## Features

- **Custom providers.** Configure names, model prefixes, base URLs,
  API keys, API formats, extra headers, and models. Test the connection
  before saving.
- **Multiple API formats.** OpenAI, Anthropic, Gemini, and Ollama.
- **API key pools.** Multiple keys per custom provider with rotation
  strategies, sticky round-robin, per-key RPM limits, cooldown
  handling, wake-up, testing, and usage statistics.
- **Model combos.** Ordered fallback chains with fallback, round-robin,
  and random strategies.
- **Unified API.** Chat, messages, responses, embeddings, image, video,
  audio, search, web fetch, and MCP endpoints through one gateway.
  Streaming works on chat, messages, and responses.
- **Web dashboard.** Status, models, Add Key, key pools, local quotas,
  combos, usage, logs, playground, and settings from your browser.
- **Gateway keys.** Separate keys for client applications with usage
  limits, expiration dates, and model or custom provider restrictions.
- **Token-saving tools.** Optional RTK, Caveman, Ponytail, and pxpipe.
- **Backup and recovery.** Back up and restore the database, update the
  binary with SHA256 verification, or roll back to a previous binary.

## Quick Start

Install NekoRouter from Termux:

```bash
curl -fsSL https://raw.githubusercontent.com/daoischain-bot/nekorouter/main/install.sh | bash
```

Start the gateway:

```bash
cd ~/nekorouter
termux-wake-lock
./nekorouter
```

Open the dashboard at `http://127.0.0.1:20128/dashboard` and sign in
with the local API key displayed when the server starts. Go to
**Add Key**, add a custom provider, fetch its models or enter them
manually, and save. Its models appear in the **Model** tab as
`prefix/model`.

Point your AI client at the local API:

```bash
curl http://127.0.0.1:20128/v1/chat/completions \
  -H "Authorization: Bearer API_KEY_LOKAL" \
  -H "Content-Type: application/json" \
  -d '{"model":"prefix/model","messages":[{"role":"user","content":"Hello!"}]}'
```

Replace `API_KEY_LOKAL` with your local API key and `prefix/model`
with a model name from the **Model** tab.

| Service | URL |
| --- | --- |
| API base URL | `http://127.0.0.1:20128/v1` |
| Web dashboard | `http://127.0.0.1:20128/dashboard` |

Application data is stored in `~/.nekorouter/`.

Upgrading from the old `9router-termux` name: run the install command
above. The installer stops the old server through its own verified
`stop` command, makes a safety backup of `~/.9router-termux`, then
moves the data and install folder to the new names. Nothing is merged
or deleted silently. If both old and new data exist, the installer
refuses and asks you to move one manually.

## API Key Pools

A custom provider can contain multiple API keys. NekoRouter supports:

- Priority-based rotation
- Round-robin rotation with sticky sessions
- Remaining-quota-based selection
- Latency-based selection
- Weighted-random selection
- Per-key RPM limits
- Automatic cooldown after rate limits or errors, with manual wake-up
- Bulk key import, one key per line
- Bulk testing, enabling, disabling, and deletion
- Key usage statistics

Keys from older versions that are not associated with a custom provider
are preserved as inactive archived entries. To use one again, edit the
entry, provide a valid base URL, and enable it.

## Model Combos

Model Combos arrange multiple models into an ordered fallback chain. If
a model request fails, the gateway moves on to the next configured
model. Round-robin and random strategies spread requests across the
members instead.

This keeps model selection and fallback behavior in the gateway instead
of requiring each client application to implement its own switching
logic.

## API Reference

All `/v1` endpoints require either a local API key or a Gateway Key.
Streaming is supported on chat, messages, and responses.

| Method | Endpoint |
| --- | --- |
| POST | `/v1/chat/completions` |
| POST | `/v1/messages` |
| POST | `/v1/messages/count_tokens` |
| POST | `/v1/responses` |
| POST | `/v1/responses/compact` |
| GET | `/v1/models` |
| GET | `/v1/models/{id}` |
| POST | `/v1/embeddings` |
| POST | `/v1/images/generations` |
| POST | `/v1/videos` |
| POST | `/v1/videos/generations` |
| POST | `/v1/audio/speech` |
| POST | `/v1/audio/transcriptions` |
| GET | `/v1/audio/voices` |
| POST | `/v1/search` |
| POST | `/v1/web/fetch` |
| POST | `/mcp` |
| GET | `/healthz` |

## Token Optimization

Optional features that reduce unnecessary token usage, toggled from the
dashboard's **Atur** (Settings) tab:

| Feature | Purpose |
| --- | --- |
| RTK | Compresses tool messages and long outputs in the conversation context. |
| Caveman | Encourages shorter model responses. |
| Ponytail | Encourages simpler coding solutions without unnecessary complexity. |
| pxpipe | Replaces large data-URI images in chat history with text placeholders. |

## Command-Line Interface

Run these commands from the installation directory:

| Command | Description |
| --- | --- |
| `./nekorouter` | Start the gateway in the foreground |
| `./nekorouter serve` | Start the server |
| `./nekorouter status` | Show server status, version, port, and PID |
| `./nekorouter stop` | Stop the server |
| `./nekorouter restart` | Restart the server in the background |
| `./nekorouter log [n]` | Show recent request logs, `-f` to follow |
| `./nekorouter update` | Update the binary with SHA256 verification |
| `./nekorouter rollback` | Restore the previous binary backup |
| `./nekorouter doctor` | Check ports, data, keys, custom providers, and disk space |
| `./nekorouter version` | Show the installed version |
| `./nekorouter help` | Show available commands |

## Data and Security

- The gateway binds to `127.0.0.1:20128` by default, loopback only.
- Application data is stored in a local SQLite database. The database
  is plaintext, like the upstream design, with restricted file
  permissions. Keep your Termux home private.
- Automatic backups retain the seven most recent copies.
- Restoring a backup creates a safety backup first.
- Binary updates are verified with SHA256 before installation.
- Binary rollback is available through the CLI and dashboard.

## Project Structure

```text
src/
├── main.rs             # Server, API, key pools, combos, dashboard API
├── cli.rs              # CLI commands
├── translate.rs        # API format translation
└── rtk.rs              # RTK and pxpipe

static/
└── dashboard.html      # Web dashboard

install.sh              # Termux installer
scripts/                # test_install.sh and visual_test.py
.github/workflows/      # Build, visual, and installation workflows
dist/                   # ARM64 binary, VERSION, and SHA256SUMS.txt
Cargo.toml, Cargo.lock  # Rust package
CHANGELOG.md            # Release history
LICENSE, NOTICE         # MIT license and upstream attribution
```

## Build and Test

CI builds the `aarch64-linux-android` binary and commits the release
trio (`dist/nekorouter-arm64`, `dist/VERSION`, `dist/SHA256SUMS.txt`)
in one atomic commit. Locally:

```bash
cargo test --release --locked
bash scripts/test_install.sh
python3 scripts/visual_test.py --file static/dashboard.html --all-tabs
```

## License

NekoRouter is an independent project released under the MIT License. It
is not an official 9Router product.

See [LICENSE](LICENSE) and [NOTICE](NOTICE) for upstream attribution.
