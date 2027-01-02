# bof3-studio-server

Single-origin Rust HTTP and WebSocket server for Studio previews, slice playback, and native editor clients.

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

All flags are optional. With no arguments, the server binds `127.0.0.1:8080`, reports healthy JSON on `/api/v1/health`, returns an empty VFS index, and returns `404` for disc endpoints.

## Dual-listener mode

Pass `--public-bind ADDR` (`BOF3_PUBLIC_BIND`) with `--bind ADDR` (`BOF3_BIND`) to serve two isolated routers from one process over shared read-only directories:

- `--bind` (private, behind reverse-proxy auth): serves Studio, previews, WebAssembly engines, and all configured authoring, disc, slice, VFS, mod, remaster, and modpack routes.
- `--public-bind` (public edge): allows only `GET`, `HEAD`, and `OPTIONS` for previews (`/`, `/p/{slug}/`, `/play/`, `/bof3-previews/{path}`), engines (`/engines/{path}`, `/api/v1/engines`), `/health`, `/api/v1/health`, and `/api/v1/capabilities`. It reports `false` for `studio`, `disc`, `capture`, `slices`, and `mods`, and returns an empty workspace list. Private routes are unmounted (`404` on `GET`/`HEAD`, `405` on writes).

Set `--public-site-url URL` (`BOF3_PUBLIC_SITE_URL`) so public Open Graph tags use the public origin instead of `--public-url` (`BOF3_PUBLIC_URL`). When unset, the public listener derives its origin from `X-Forwarded-Proto` and `Host`.

## Local native authoring

On Unix, run a trusted editor host and matching game module next to the browser player. Use an empty workspace on loopback. The editor loads native code into the server process, and only startup flags select the module and data.

```sh
cargo build --locked --release -p bof3-studio-server --features editor-ffi
target/release/bof3-studio-server \
  --bind 127.0.0.1:8080 --workspace "$WORKSPACE" \
  --previews-dir "$PREVIEWS" --engine-dir "$ENGINES" --default-engine openbof3 \
  --editor-host "$EDITOR_HOST" --game-module "$GAME_MODULE" --editor-disc "$GAME_DATA"
```

`--editor-disc` accepts a directory, CUE, or image and mounts it under `disc/` inside the editor SDK without changing HTTP disc, VFS, or workspace settings. Use `--editor-pack` alone for a standalone dev pack, or repeat it with `--editor-disc` to preview mods. Mount only trusted packs, because their scripts can run in the editor. Host or module failures stop startup.

Open `/studio/engine/` and check for **Live preview**. The editor requests a 640x360 GPU frame at 30 Hz. Use `/play/` for the WebAssembly player. See the [Studio editing guide](https://github.com/raulcorreia7/bof3-previews#edit-a-field-in-bof3-studio) for field controls.

`GET /api/v1/health` sets `native_editor: true` only for writable native sessions. `--read-only` disables the native control socket and writes. Because browser WebSockets do not send bearer headers, run local live controls on loopback without `--auth-token`. Container builds leave `CARGO_FEATURES` empty by default; pass `--build-arg CARGO_FEATURES=editor-ffi` to enable native editor support. Non-loopback `--bind` rejects `--editor-host` unless `--allow-remote-editor` (`BOF3_ALLOW_REMOTE_EDITOR=true`) is paired with a non-empty `--auth-token` (`BOF3_AUTH_TOKEN`).

- `GET /api/v1/studio/engine/views`: returns the 10 preview view specs, installed WebAssembly engines, active Studio engine, backend kind, play mode, metrics, and 12 state domains.
- `POST /api/v1/studio/engine/select`: accepts `{"engine":"openbof3"}` to switch the active Studio engine without changing `--public-bind`.
- `POST /api/v1/studio/engine/preview`: validates view, area, encounter, boss, spell, caster, camera offset, lighting/shadow toggles, state patch, asset reload, and play mode, then dispatches native commands on `dynamic_ffi` or `load_scene`/state patches on mock and external hosts.
- `POST /api/v1/studio/engine/field`: reads all `field_info` pages under one host lock and returns area, dimensions, player, cells, and models together (`409` if missing).
- `POST /api/v1/studio/engine/command`: accepts `{"command":"status"}`. Check the reply for `err:` even on HTTP 200. Supported field commands: `preview_area AREA`, `field_height X Z Y`, `field_model ID X Y Z YAW SCALE`, `field_camera X Z`, `field_camera reset`, `field_pick U V`, `field_project X Y Z [MODEL_ID]`, `field_geometry ID [OFFSET]` (paginate with `next` until zero; game vertex IDs start at 0, Studio displays 1), `field_vertex ID VERTEX X Y Z`, `field_vertex ID VERTEX local X Y Z`, and `field_vertex ID VERTEX reset`.
- `POST /api/v1/studio/engine/field/mod`: accepts `title` and `patch` (schema 1) and returns a ZIP containing `pack.toml` and `field/edits.json`. Only an explicit `control_script` adds `scripts/control.luau`. Total field edit budget across mounted packs is 1 MiB.
- `GET /api/v1/studio/engine/state?domain=world`: reads the current state for a domain.

## Docker Compose

Copy `.env.example` to `.env`, set `BOF3_DISC_PATH`, `BOF3_CUE_PATH`, and `BOF3_PREVIEWS_DIR`, then run:

```sh
docker compose up -d --build
```

Use `docker compose watch` during development to rebuild on Rust changes while previews stay live over a read-only bind mount.

By default Compose binds `0.0.0.0:8765` and `[::]:8765` so LAN and Tailscale clients can reach `http://<lan-ip>:8765/bof3-previews/`. Put authenticated HTTPS in front of remote access.

Every response sets `X-Content-Type-Options: nosniff`. On trustworthy origins (`localhost`, `127.0.0.0/8`, `[::1]`, HTTPS, `X-Forwarded-Proto: https`, or `Forwarded: proto=https`), responses also set:

- `Cross-Origin-Opener-Policy: same-origin`
- `Cross-Origin-Embedder-Policy: require-corp`
- `Cross-Origin-Resource-Policy: same-origin`

Plain HTTP LAN and Tailscale origins omit `COOP` and `COEP` and send `Cross-Origin-Resource-Policy: cross-origin`. Terminate HTTPS (for example `tailscale serve --bg 8765`) when threaded `SharedArrayBuffer` WebAssembly is needed over a network.

## HTTP contract

### Health and static hosting

- `GET /api/v1/health` and `GET /health`: return `{"ok": true, "disc": <bool>, "capture": <bool>, "studio": <bool>, "default_engine": <string|null>, "engine_url": <"/engines/latest/"|null>, "slices": <bool>, "mods": <bool>, "native_editor": <bool>}`.
- `GET /api/v1/engines`: returns `{"engines": ["..."], "default": <string|null>, "latest": <"/engines/latest/"|null>, "entries": [{"id", "label", "url", "latest"}]}` for top-level entries in `--engine-dir`. `--default-engine` (`BOF3_DEFAULT_ENGINE`) picks the default (else `bof3-enhanced` if present, else the first entry).
- `GET /engines/{path}` and `/engines/latest/{path}`: serve files from `--engine-dir` with MIME detection (including `application/wasm`). Trailing slashes serve `index.html`; missing slashes redirect with `307` and keep query strings.
- `GET /` and `GET /{path}`: serve `index.html` and static assets from `--previews-dir`.
- `GET` and `HEAD /bof3-previews/private/{path}`: serve direct files from `--private-dir` with byte-range streaming and `Cache-Control: private, no-store` (no listings, excluded from `/api/v1/*`).

Container images publish to `ghcr.io/raulcorreia7/bof3-studio-server:latest` with previews (`/opt/bof3-studio/previews`), `bof3-enhanced` (`/opt/bof3-studio/engines/bof3-enhanced`), and optional `openbof3` (`/opt/bof3-studio/engines/openbof3` when `OPENBOF3_WASM_IMAGE` is set). No retail files are included.

### Disc metadata and byte-range streaming

- `GET /api/v1/disc/info`: returns `{"total_bytes": <u64>, "sector_size": <u32>, "etag": "\"<uuid>\"", "serial": "<string>", "cue_text": "<string>"}`. `sector_size` defaults to `2352`; omitted serial and CUE are empty strings. `etag` is a strong quoted validator generated per mount.
- `GET` and `HEAD /api/v1/disc/range` (alias `/api/v1/disc/bin`): share one immutable handle with concurrent `pread` and a 64 MiB default (`--cache-mb`) sharded SIEVE cache.
  - `HEAD`: `200 OK` with `Content-Length`, `ETag`, and `Accept-Ranges: bytes`.
  - `Range: bytes=first-last`: returns `206 Partial Content` for one valid range with `Content-Range`, `Content-Length`, `ETag`, `Accept-Ranges: bytes`, and `Content-Type: application/octet-stream`.
  - Missing, invalid, out-of-bounds, or multi-range headers return `416 Range Not Satisfiable` with `Content-Range: bytes */<total_bytes>`.
  - `If-Match` and `If-Range`: strong ETag check; stale, weak, or malformed values return `412 Precondition Failed` without falling back to `200 OK`.
  - `If-None-Match`: returns `304 Not Modified` on match.
  - In-place changes to length or mtime fail with `409 Conflict`. Restart to mount a new image.

### Virtual filesystem and mod packs

- `GET /api/v1/vfs/index`: returns sorted `{"files": [{"path": "...", "size": <u64>}]}` from `--vfs-dir` (or `--mods-dir` if `--vfs-dir` is unset), covering flat files, nested directories, and `.zip` packs (with `.pk4` read fallback, indexed as `<pack>/<entry>`). Symlinks and unsafe entries are skipped.
- `GET /api/v1/vfs/{path}` (alias `/api/v1/vfs/file/{path}`): serves one file with `200 OK` or single-range `206 Partial Content` (`416` on invalid or multi-range headers). Stored ZIP entries use `pread` over cached handles; Deflate entries stream with backpressure. Traversal returns `400`, escaping symlinks or unsafe entries return `403`, and requesting an archive path without an entry returns `404`.
- `GET /api/v1/mods/list`: returns `{"packs": ["..."]}` for top-level directories and `.zip` archives (plus `.pk4` read fallback) in `--mods-dir`.
- `GET /api/v1/mods/{pack}/{path}`: serves one entry from `--mods-dir` with full or single-range reads.

### Slices and capture

- `GET /api/v1/slices/{id}/manifest`: reads `slices/{id}/manifest.json`, validates paths and bounds, converts sector extents (`lba`, `count`, `sector_size`) to byte spans, merges adjacent or overlapping spans while keeping gaps, deduplicates asset refs, and returns `id`, `ranges`, `assets`, and optional `state` metadata (`name`, `size`).
- `GET /api/v1/slices/{id}/state`: streams the snapshot file beside `manifest.json`.
- `POST /api/v1/capture`: accepts `{"id": "<slice>"}` when `--engine-bin` and `--slices-dir` are set. Runs one capture at a time with a 60-second timeout, invokes `<engine-bin> capture --slice <id> --slices-dir <dir>` plus `--disc` and `--mods-dir` when configured, and returns `image/png`.
