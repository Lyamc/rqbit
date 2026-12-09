# rqbit (fork)

[rqbit](https://github.com/ikatson/rqbit) is a BitTorrent client written in Rust, with an HTTP API, a Web UI and a reusable library. This is a fork that tracks upstream and adds some extras:

- **GPUI interface** — a second UI built on [GPUI](https://gpui.rs), native and WebAssembly (`rqbit gui`, `/gpui/`), which can also register as the magnet/.torrent handler.
- **Better web performance** — gzip/brotli/zstd for responses and request bodies, and the torrent list streamed over WebSocket as a snapshot plus deltas (with a polling fallback).
- **Better handling and recovery from errors** — soft I/O recovery that redownloads only the failed piece, disk-full detection that pauses and resumes by itself, backoff, and repair of damaged files. A persistent, size-capped event log records what happened.
- **qBittorrent-style preferences** — a Configure dialog with categories, queueing, automation rules (stalled torrents, seeding limits, full-speed window), download order and per-torrent overrides.
- **Completion pipeline** — ordered actions on finish (shell hook, move/copy, auto-organize, drop incomplete suffix), moving the whole folder or files as they complete, and live move/rename of active torrents.
- **Practical file handling** — incomplete-file extension, portable file names that are valid on Windows, Linux and macOS, and adoption of partial files left by another client.
- **Adding torrents** — magnets resolve in the background (persisted across restarts), an Add dialog whose adds start when it closes, `.zip` uploads, server-side file browsing and a JSON add body.
- **Housekeeping** — orphan cleanup with quarantine/restore, public IP lookup, and remove policies (keep, delete, finish what's done).
- **Non-blocking task queue** — bulk actions and adds run in a queue opened from the header: progress, reorder/pause/stop, and a rolling log of the last 100 actions, including server-side work such as rules, repairs, cleanup and removals.

Everything upstream still works. New server settings live in `preferences.json` next to the session data and are edited in the web UI's **Configure** dialog, the GPUI Preferences panel, or through `GET/POST /torrents/preferences`; `GET /` on the HTTP API lists every endpoint.

## Build

```sh
cargo build --release -p rqbit --no-default-features --features rust-tls,webui,prometheus
```

`webui` needs npm. Add `gpui` for `rqbit gui`, or build the standalone client with `cargo build --release -p rqbit-gpui --features rustls`. Tests: `cargo test -p librqbit --lib`.

## Run

```sh
rqbit server start ~/Downloads
```

Download something without a server:

```sh
rqbit download -o ~/Downloads 'magnet:?xt=urn:btih:...'
```

The Web UI is at <http://localhost:3030/web/>, the HTTP API at <http://127.0.0.1:3030/>.

## Docs

- [Upstream README](https://github.com/ikatson/rqbit#readme) — installation, CLI options, HTTP API, streaming, UPnP, mDNS, Nix, supported BEPs, etc.
- [GPUI client](crates/rqbit-gpui/README.md) — building it, native/WASM, magnet handlers.
- [Fork feature details](docs/fork.md) — the full, per-feature description (kept out of this README to keep it short).
