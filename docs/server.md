# bof3-studio-server

Single-origin Rust HTTP server for Studio previews, minimal-slice playback, and native thin clients.

## Usage

```sh
cargo run --locked -p bof3-studio-server -- \
  --bind 127.0.0.1:8080 \
  --disc image.bin \
  --sector-size 2352 \
  --serial SLUS-00422 \
  --cue image.cue \
  --slices-dir slices \
  --mods-dir mods \
  --vfs-dir vfs \
  --previews-dir previews \
  --private-dir private \
  --engine-dir engines \
  --engine-bin ./bof3-engine
```

All flags are optional. With no arguments, the server binds to `127.0.0.1:8080`, reports healthy
JSON on `/api/v1/health`, returns an empty VFS index, and returns `404` for disc endpoints.

## Dual-listener public previews mode

Pass `--public-bind ADDR` (or `BOF3_PUBLIC_BIND`) alongside `--bind ADDR` (`BOF3_BIND`) to serve
two isolated routers from one process and shared read-only directories:

- `--bind` (private, behind reverse-proxy authentication): serves the full Studio workbench,
  previews, WebAssembly engines, and any configured authoring, disc, slice, VFS, mod, remaster,
  or modpack routes.
- `--public-bind` (public edge): allows only `GET`, `HEAD`, and `OPTIONS`, mounts only previews
  (`/`, `/p/{slug}/`, `/play/`, `/bof3-previews/{path}`), WebAssembly engines (`/engines/{path}`,
  `/api/v1/engines`), `/health`, `/api/v1/health`, and `/api/v1/capabilities`, and returns
  `studio: false`, `disc: false`, `capture: false`, `slices: false`, and `mods: false` on health
  plus `studio: false` and empty workspaces on capabilities. Studio, private, authoring, disc,
  slice, VFS, mod, remaster, and modpack paths are not mounted and are shadowed to `404` on
  `GET`/`HEAD` (`405` on mutating methods).

Set `--public-site-url URL` (`BOF3_PUBLIC_SITE_URL`) so public Open Graph canonical tags emit the
public origin rather than `--public-url` (`BOF3_PUBLIC_URL`). When `--public-site-url` is omitted,
the public listener derives its origin from `X-Forwarded-Proto` and `Host`.

## Local native authoring

On Unix, run a trusted editor host and matching game module alongside the browser player.
Choose an empty workspace and keep the server on loopback. The editor loads native code into
the server process. Only startup flags select the module and its data.

```sh
cargo build --locked --release -p bof3-studio-server --features editor-ffi
target/release/bof3-studio-server \
  --bind 127.0.0.1:8080 --workspace "$WORKSPACE" \
  --previews-dir "$PREVIEWS" --engine-dir "$ENGINES" --default-engine openbof3 \
  --editor-host "$EDITOR_HOST" --game-module "$GAME_MODULE" --editor-disc "$GAME_DATA"
```

`--editor-disc` accepts a directory, CUE or image. The editor SDK mounts it under
`disc/`. This leaves HTTP disc, VFS and workspace overlay settings unchanged. Use
`--editor-pack` alone for a standalone development pack or alongside `--editor-disc` to
preview a mod with a `preview:`-capable SDK. Repeat `--editor-pack` for dependencies
when using a disc. Only mount trusted packs, as their declared scripts can run in
the editor. A module with built-in data can omit these flags. Explicit host or
module failures stop startup. Leave the editor flags and `OPENBOF_EDITOR_HOST` unset
for ordinary browser playback.

Open `/studio/engine/` and check for **Live preview**. The editor requests a 640×360
GPU frame at 30 Hz. **Preview settings** switches between the game and a diagnostic
grid. **Pad** holds directions and actions over Play, Step and Replay. **Clear**
releases them. Use `/play/` for the WebAssembly player. See the
[Studio editing guide](https://github.com/raulcorreia7/bof3-previews#edit-a-field-in-bof3-studio)
for area search, picking, transforms, mesh editing, comparison, undo, patch files and scripts.

`GET /api/v1/health` includes `native_editor: true` only for writable native sessions.
`--read-only` disables the native control socket and command writes. The browser
WebSocket does not send bearer headers, so use an isolated loopback service without
`--auth-token` for local live controls. In container builds, `CARGO_FEATURES` defaults
to empty for a slim public-safe image; pass `--build-arg CARGO_FEATURES=editor-ffi` to
compile native editor support. Non-loopback `--bind` rejects `--editor-host` by default;
for trusted reverse-proxy deployments behind Authelia, `--allow-remote-editor`
(`BOF3_ALLOW_REMOTE_EDITOR=true`) opts in only when paired with a non-empty
`--auth-token` (`BOF3_AUTH_TOKEN`), and native authoring routes remain excluded from
`--public-bind`.

- `GET /api/v1/studio/engine/views`: returns the 10 OpenBOF3 preview view descriptors
  (`field`, `battle`, `spells`, `camp`, `dialogue`, `fishing`, `fairy_village`,
  `dragon_forms`, `shaders_mods`, `menus_ui`), installed WASM engines, active Studio
  engine, backend kind, play mode, metrics, and the 12 supported state domains.
- `POST /api/v1/studio/engine/select`: accepts `{"engine":"openbof3"}` to switch the
  active Studio engine (`/engines/latest/` and `/api/v1/health` on `--bind`) between
  installed runtimes without changing `--public-bind`.
- `POST /api/v1/studio/engine/preview`: validates view, area, encounter, boss, spell,
  caster, camera offset, lighting/shadow toggles, state domain/patch, asset reload, and
  play mode, then dispatches native `DevBridge` commands when `dynamic_ffi` is active or
  structured `load_scene` / state patches on mock and external hosts.

- `POST /api/v1/studio/engine/field` takes an empty JSON object. The server reads
  all `field_info` pages under one host lock. It returns the area, dimensions, player,
  row-major cells and models together. Missing field data returns HTTP 409.
- `POST /api/v1/studio/engine/command` accepts JSON such as `{"command":"status"}`.
  Check the reply for `err:` even on HTTP 200. The modern module supports
  `preview_area AREA`, `field_height X Z Y`, `field_model ID X Y Z YAW SCALE`,
  `field_camera X Z` and `field_camera reset`. After the first rendered frame,
  `field_pick U V` returns the model or tile under normalized viewport coordinates.
  `field_project X Y Z [MODEL_ID]` projects the axes and visible bounds for handles.
  `field_geometry ID [OFFSET]` returns the placement’s vertices and triangles.
  Request pages at `next` until it reaches zero. The game numbers vertices from
  zero and Studio shows them starting at one. Use `field_vertex ID VERTEX X Y Z`
  for a world position, `field_vertex ID VERTEX local X Y Z` to replay a saved
  edit in model space or `field_vertex ID VERTEX reset` to restore one point.
- `POST /api/v1/studio/engine/field/mod` accepts a JSON object with `title` and
  `patch` (the schema 1 field edit document). It returns a ready-to-mount ZIP
  containing `pack.toml` and `field/edits.json`. Only an explicit `control_script`
  string adds `scripts/control.luau`, which can run when mounted. Area and title determine the
  pack ID. The server validates numeric edits and rejects unexpected fields.
  The native module checks tile and mesh membership against the mounted game.
  The total field edit budget for all mounted packs is 1 MiB.
- `GET /api/v1/studio/engine/state?domain=world` reads the current field state.

## Docker Compose

Copy `.env.example` to `.env` at the repository root and set `BOF3_DISC_PATH`, `BOF3_CUE_PATH`,
and `BOF3_PREVIEWS_DIR` to your local paths. Then start the container:

```sh
docker compose up -d --build
```

Use Compose Watch during server development to rebuild and restart automatically when Rust sources
or manifests change while preview assets stay live over the read-only bind mount:

```sh
docker compose watch
```

The server defaults to no authentication or TLS. An optional bearer token protects writes and native control sockets. Keep inputs private, use trusted preview and engine
code, and front remote access with authenticated HTTPS. By default `docker compose up -d` binds
`0.0.0.0:8765` and `[::]:8765` so LAN and Tailscale subnet clients can reach
`http://<lan-ip>:8765/bof3-previews/`.

Every response sets `X-Content-Type-Options: nosniff`. For trustworthy origins (`localhost`,
`127.0.0.0/8`, `[::1]`, or HTTPS requests including `X-Forwarded-Proto: https` and
`Forwarded: proto=https`), responses also set:

- `Cross-Origin-Opener-Policy: same-origin`
- `Cross-Origin-Embedder-Policy: require-corp`
- `Cross-Origin-Resource-Policy: same-origin`

Plain HTTP LAN and Tailscale IP origins omit `COOP` and `COEP` (which browsers ignore on
untrustworthy origins) and send `Cross-Origin-Resource-Policy: cross-origin`. To enable
`crossOriginIsolated` for threaded `SharedArrayBuffer` WASM over LAN or Tailscale, terminate HTTPS
in front of the server (for example `tailscale serve --bg 8765` or a reverse proxy that forwards
`X-Forwarded-Proto: https`).

## Unified HTTP Contract

### Health and static hosting

- `GET /api/v1/health` and `GET /health`: return `{"ok": true, "disc": <bool>, "capture": <bool>, "default_engine": <string|null>, "engine_url": <"/engines/latest/"|null>}`.
- `GET /api/v1/engines`: returns `{"engines": ["..."], "default": <string|null>, "latest": <"/engines/latest/"|null>, "entries": [{"id", "label", "url", "latest"}]}` for top-level entries in `--engine-dir`. Set `--default-engine` (`BOF3_DEFAULT_ENGINE`) to pin the preferred engine (defaults to `bof3-enhanced` when present, else the first engine).
- `GET /engines/{path}` and `/engines/latest/{path}`: serve files from `--engine-dir` with MIME detection (including `application/wasm`). `/engines/latest/` aliases the preferred engine. Requesting an engine directory with a trailing slash (`/engines/latest/` or `/engines/{name}/`) serves `index.html`; omitting the trailing slash redirects (`307`) with the trailing slash while preserving query parameters such as `?embed=studio`.
- `GET /` and `GET /{path}`: serves `index.html` and static assets from `--previews-dir`.
- `GET` and `HEAD /bof3-previews/private/{path}`: serves direct files from `--private-dir` with byte-range streaming and `Cache-Control: private, no-store` (no directory listing and excluded from `/api/v1/*`).

Prebuilt container images are published to `ghcr.io/raulcorreia7/bof3-studio-server:latest` with the public previews UI (`/opt/bof3-studio/previews`), `bof3-enhanced` (`/opt/bof3-studio/engines/bof3-enhanced`), and optional `openbof3` (`/opt/bof3-studio/engines/openbof3` when `OPENBOF3_WASM_IMAGE` is set) pre-bundled and zero retail files included.

### Disc metadata and byte-range streaming

Used by both Studio web previews and native HTTP disc clients (`--disc-url`).

- `GET /api/v1/disc/info`: returns `{"total_bytes": <u64>, "sector_size": <u32>, "etag": "\"<uuid>\"", "serial": "<string>", "cue_text": "<string>"}`.
  `sector_size` defaults to `2352`. Omitted `--serial` and `--cue` values are empty strings.
  `etag` is a quoted strong validator generated per mount.
- `GET` and `HEAD /api/v1/disc/range` and alias `GET` and `HEAD /api/v1/disc/bin`:
  serve the exact same handler over a single immutable file handle using concurrent positional `pread` backed by a 64 MiB default (configurable via `--cache-mb`) sharded O(1) SIEVE cache.
  - `HEAD`: returns `200 OK` with `Content-Length`, `ETag`, and `Accept-Ranges: bytes`.
  - `Range: bytes=first-last`: requires a single valid byte range and returns `206 Partial Content` with exact `Content-Range`, `Content-Length`, `ETag`, `Accept-Ranges: bytes`, and `Content-Type: application/octet-stream`.
  - Missing, malformed, out-of-bounds, or multi-range headers return `416 Range Not Satisfiable` with `Content-Range: bytes */<total_bytes>`. The server never falls back to a full `200 OK` image transfer.
  - `If-Match`: evaluated with strong ETag comparison (used by native `HttpDiscSource`). Mismatched, weak, or malformed values return `412 Precondition Failed`.
  - `If-Range`: evaluated with strong ETag comparison (used by web clients). Stale or malformed values return `412 Precondition Failed` instead of falling back to a full image transfer.
  - `If-None-Match`: returns `304 Not Modified` when the tag matches.
  - In-place modification of the mounted file (length or modification timestamp change) fails closed with `409 Conflict`. Restart the server to mount a replacement image.

### Virtual filesystem (VFS) and mod packs

Used by Studio slice playback and native HTTP VFS clients (`--vfs-url`).

- `GET /api/v1/vfs/index`: returns `{"files": [{"path": "...", "size": <u64>}]}` sorted by canonical relative `path`.
  - When `--vfs-dir` is set, the index covers flat top-level files, nested flat directory trees (such as `emi/bin/test.emi/1`), and `.zip` packs (with edge-only `.pk4` read fallback, indexed as `<pack>/<entry>`).
  - When `--vfs-dir` is omitted and `--mods-dir` is set, the index falls back to `--mods-dir` (top-level directories and `.zip` packs with edge-only `.pk4` read fallback).
  - Symlinks and unsafe archive entries are excluded.
- `GET /api/v1/vfs/{path}` and alias `GET /api/v1/vfs/file/{path}`:
  serve an individual file from `--vfs-dir` (or `--mods-dir` fallback). Encode each path segment separately (for example `art/a%20b`).
  - Returns `200 OK` with exact `Content-Length` for full reads, or `206 Partial Content` with exact `Content-Range` when a single `Range` header is supplied (`416` on invalid or multi-range headers).
  - Flat files seek directly; stored ZIP entries use positional `pread` over cached handles; Deflate entries stream through bounded buffers with backpressure and stop on disconnect.
  - Path traversal components return `400 Bad Request`; escaping symlinks and unsafe archive entries return `403 Forbidden`; requesting an archive file directly without an entry path returns `404 Not Found`.
- `GET /api/v1/mods/list`: returns `{"packs": ["..."]}` listing top-level directories and `.zip` archives (plus legacy `.pk4` read fallback) in `--mods-dir`.
- `GET /api/v1/mods/{pack}/{path}`: serves an individual pack entry from `--mods-dir` with full or single-range transfer.

### Slice manifests, state, and native capture

- `GET /api/v1/slices/{id}/manifest`: reads `slices/{id}/manifest.json`, validates paths and disc bounds, converts sector extents (`lba`, `count`, `sector_size`) to byte spans, merges overlapping or adjacent spans while preserving gaps, deduplicates asset references, and returns `id`, `ranges`, `assets`, and optional `state` metadata (`name`, `size`).
- `GET /api/v1/slices/{id}/state`: streams the declared snapshot file beside `manifest.json`.
- `POST /api/v1/capture`: accepts `{"id": "<slice>"}` when `--engine-bin` and `--slices-dir` are configured. Runs at most one capture at a time with a 60-second timeout, invokes `<engine-bin> capture --slice <id> --slices-dir <dir>` plus configured `--disc` and `--mods-dir`, buffers PNG stdout into an anonymous temporary file, and returns `image/png`.
