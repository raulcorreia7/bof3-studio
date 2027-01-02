# BOF3 Studio

**BOF3 projects:** [Decompilation](https://github.com/raulcorreia7/bof3-decomp) · [Classic](https://github.com/raulcorreia7/bof3-classic) · [Enhanced](https://github.com/raulcorreia7/bof3-enhanced) · [Downloads](https://github.com/raulcorreia7/bof3-downloads)
[Tools](https://github.com/raulcorreia7/bof3-tools) · [Player](https://github.com/raulcorreia7/bof3-player) · [Studio](https://github.com/raulcorreia7/bof3-studio) · [Mod packs](https://github.com/raulcorreia7/bof3-modpacks) · [Mod releases](https://github.com/raulcorreia7/bof3-mods) · [OpenBOF](https://github.com/raulcorreia7/openbof3) · [Wiki](https://github.com/raulcorreia7/bof3-wiki) · [Status](https://github.com/raulcorreia7/bof3-status)

Studio builds `bof3-studio-server`, the unified single-origin Rust Axum server for *Breath of
Fire III* previews, WASM engine streaming, disc/VFS range serving, and headless Studio authoring
(`/api/v1/studio/*`, backed by `bof3-studio-core` from
[BOF3 Tools](https://github.com/raulcorreia7/bof3-tools)). [License](LICENSE) · [Notice](NOTICE)

## Compare and edit

BOF3 Studio uses one web application for comparison, field editing and scripts. Build the
[Studio web interface](https://github.com/raulcorreia7/bof3-previews) and pass its `dist/`
directory to `--previews-dir`. Existing comparison links stay at `/p/<slug>/`. The same
application opens the field editor at `/studio/engine/` when a native game is connected.
Follow [local native authoring](server/bof3-studio-server/README.md#local-native-authoring)
to connect an editor SDK, your game module and your disc. Static hosting and read-only
deployments still support comparison without access to the editor.

## Local unified server

```sh
cargo run --locked -p bof3-studio-server -- --previews-dir previews --engine-dir engines \
  --workspace workspace --slices-dir slices --mods-dir mods --vfs-dir vfs --disc image.bin
```

For standalone CLI workflows and the optional native desktop window (`bof3-edit`), build from
[BOF3 Tools](https://github.com/raulcorreia7/bof3-tools). Game data stays outside Git. To extract
a disc, use `bof3 disc extract` from [BOF3 Tools](https://github.com/raulcorreia7/bof3-tools).

All inputs are optional. The server defaults to `127.0.0.1:8080` and has no authentication.
Keep the inputs private, use trusted preview and engine code, and serve remote clients over
authenticated HTTPS. Open `/` for the preview's `index.html`. Use `GET /api/v1/health` to check
disc and capture availability. `GET /api/v1/engines` lists top-level names under `engines` in
the response. Fetch the files at `/engines/{path}`. All responses set COOP, COEP and CORP
for same-origin isolation. Use localhost or a secure context for threaded WASM. See
[server/bof3-studio-server/README.md](server/bof3-studio-server/README.md) for the full
HTTP contract shared by Studio previews and native HTTP streaming clients.

For each slice, place a `manifest.json` in its own directory, e.g. `slices/intro/manifest.json`.
Record the reads needed by the engine for that slice. Omit unused fields.

```json
{
  "ranges": [{"lba": 12, "count": 2, "sector_size": 2352}, {"offset": 32, "length": 8}],
  "assets": [{"pack": "example.zip", "path": "ui/icon.png"}],
  "state": "start.bof3snap"
}
```

On Play, fetch `GET /api/v1/slices/intro/manifest`. It returns the slice `id`, sorted
`ranges` in bytes (offset and length), unique `assets` and `state` (name and size or null).
Sector numbers are zero-based in the configured flat image. The server merges adjacent
and overlapping reads and preserves gaps. It relies on the author's dependency list.

- Send one `Range: bytes=first-last` per span to `GET /api/v1/disc/range` or its alias
  `GET /api/v1/disc/bin`, with inclusive endpoints. A successful read returns 206. Missing,
  invalid or multiple ranges return 416. Use HEAD for length and ETag, If-None-Match to
  revalidate (304), and If-Match or If-Range to guard against mount changes (412 without
  falling back to a full transfer). Keep the image immutable and restart after changing it.
- Native clients can get `total_bytes`, `sector_size`, `etag`, `serial` and `cue_text` from
  `GET /api/v1/disc/info`. Set `--sector-size` (default 2352), `--serial` and `--cue FILE`
  for the image. Omitted serial and CUE text are empty strings. The server returns the
  configured UTF-8 CUE text verbatim, so use relative filenames.
- Fetch `GET /api/v1/slices/intro/state` only when declared. Place the local snapshot or
  setup file beside the manifest. The server retains no per-player state.
- Fetch individual assets at `GET /api/v1/mods/{pack}/{path}`. `GET /api/v1/mods/list`
  returns `packs` with directory names and canonical `.zip` filenames (with edge-only `.pk4`
  read fallback). Stored and Deflate entries stream without extraction. Encode each URL
  component separately.
- `GET /api/v1/vfs/index` lists `files` with `path` and `size` in bytes from `--vfs-dir`
  (supporting flat files, nested directories such as `emi/bin/test.emi/1`, and `.zip` packs
  with edge-only `.pk4` read fallback) or falls back to `--mods-dir`. Fetch bytes at `GET /api/v1/vfs/{path}` or
  `GET /api/v1/vfs/file/{path}` (or the equivalent mods URL for packs). All accept a single
  optional Range. Deflate reads decode and discard the prefix locally. Slice playback can
  skip the full index and use just the manifest.

To enable native capture, pass `--engine-bin` and `--slices-dir`. POST JSON `{"id":"intro"}`
to `/api/v1/capture`. The executable must accept `capture --slice intro --slices-dir slices`
plus any configured `--disc` and `--mods-dir`, write a PNG to stdout and exit successfully.
Only one capture runs at a time, with a 60-second timeout.

## Previewing changes and PR previews

Run a single-origin local preview combining a built `bof3-previews` site and one or more WASM
engine bundles:

```sh
cargo run --locked -p bof3-studio-server -- \
  --previews-dir ../bof3-previews/dist \
  --engine-dir engines \
  --data-dir data
```

- `--engine-dir` (or `BOF3_ENGINES_DIR`) mounts every runnable engine subdirectory containing
  `index.html` (such as `engines/bof3-enhanced/` and `engines/openbof3/`) under
  `/engines/<name>/`. Pass `--default-engine <name>` (or `BOF3_DEFAULT_ENGINE`) to choose the
  target of `/engines/latest/`, and add `--read-only` (or `BOF3_READ_ONLY=true`) to mirror
  public edge restrictions.
- To preview PR artifacts locally, download or build the target `bof3-previews` `dist/` archive
  and engine bundle into `--previews-dir` and `--engine-dir`, then verify `/`, `/p/<slug>/`,
  `/studio/`, `/play/`, `/api/v1/health`, `/api/v1/capabilities`, and `/api/v1/engines` on
  `http://127.0.0.1:8080`.
- When a server change updates HTTP or WebSocket contracts, dynamic OG routes, or engine
  discovery, pair it with the corresponding `bof3-previews` PR and link that PR under `## Links`
  in the pull request description.

## Developers

`bof3-studio-server` lives in `server/bof3-studio-server` and depends on headless
`bof3-studio-core` pinned to an exact `bof3-tools` commit in `Cargo.toml`. The legacy standalone
GPUI copy previously under `gui/bof3-studio` has been retired in favor of the unified Axum +
Svelte 5 Studio stack (optional `--features gpui` remains available in `bof3-tools`).

`make check` runs formatting, Clippy, dependency and layer checks, and the full HTTP/WebSocket
integration test suite.

## Requirements

Use the Rust toolchain in `rust-toolchain.toml`. No Vulkan or desktop display server is required.

## Provenance

This project and the underlying [bof3-decomp](https://github.com/raulcorreia7/bof3-decomp)
decompilation started over from a clean slate and contain no code from `loopyd`. Earlier work by
`loopyd` prior to that restart was limited in scope, consisting mainly of an EMI extractor
(`emi-ex`) alongside early code that required continuous cleanup and removal rather than being
carried forward.

Separately, [loopyd/bof3-decompilation](https://github.com/loopyd/bof3-decompilation) is an
unauthorized external project published from a snapshot of private `rebof3-simple` work (its
earliest 324 commits from April to July 2026 are authored by `raulcorreia7`) without permission. A
pull request to remove that private infrastructure
([loopyd/bof3-decompilation#2](https://github.com/loopyd/bof3-decompilation/pull/2)) was closed
without being merged. That repository is unaffiliated with this project.

## License

MITNC-1.0 (LicenseRef-MITNC-1.0). See [LICENSE](LICENSE) and [NOTICE](NOTICE).

[Contributor workflow and engineering rules](CONTRIBUTING.md) · [Agent guide](AGENTS.md)
