# Agent guide

`bof3-studio` is a single-crate Rust workspace (edition 2024, MSRV 1.100) containing the unified
Axum HTTP/WebSocket streaming, preview, and Studio authoring server. Read [README.md](README.md)
and [CONTRIBUTING.md](CONTRIBUTING.md) first.

## Workspace scope

- `server/bof3-studio-server`: Rust Axum HTTP/WebSocket server exposing `/api/v1/health`,
  `/api/v1/capabilities`, `/api/v1/studio/*` (including `/api/v1/studio/engine/ws` binary `B3FR`
  frames and `/api/v1/studio/engine/events` SSE via `bof3-studio-core`),
  `/api/v1/disc/{info,range,bin}`, `/api/v1/vfs/{index,file}`, `/api/v1/engines`,
  `/engines/latest/`, `/api/v1/mods/{list,pack/path}`, `/api/v1/slices/{id}/{manifest,state}`,
  `/api/v1/capture`, and the isolated `/bof3-previews/private/{*path}` route. See
  [server/bof3-studio-server/README.md](server/bof3-studio-server/README.md).

## Docker, LAN, and Tailscale rules

- Keep local disc, CUE, and mount paths in `.env` (gitignored); never commit local paths or retail
  paths into `compose.yaml` or tracked files.
- Scope `COOP`/`COEP` headers strictly to trustworthy origins (loopback plus HTTPS or
  `X-Forwarded-Proto: https`) so plain HTTP LAN access stays free of browser console errors.
- Set `Cache-Control: immutable` only on content-hashed assets; serve mutable media with
  `public, no-cache` and a strong `ETag` supporting `304 Not Modified`.

## Build and check gates

- Iterate fast with `blaze check`, `blaze test`, and `blaze build`.
- Before finishing, run `make check` (`cargo fmt --all --check`, `cargo clippy` with `-D warnings`
  across `--workspace --all-targets --locked`, `cargo deny --locked check`,
  `python3 tools/check-layers.py`, workspace tests) and `cargo build --release --locked`
  (`cargo test --release` when verifying release behavior).
- Retail tests skip when `BOF3_DISC_DIR` or `BOF3_DISC_IMAGE` is unset; run `make check-retail`
  with both set to fail on skips.

## Previewing changes and PR previews

- Run single-origin local previews with
  `cargo run --locked -p bof3-studio-server -- --previews-dir <dist> --engine-dir <engines>`
  (add `--read-only` to test public edge guards and `--default-engine <name>` when verifying
  multi-engine layouts such as `bof3-enhanced` alongside `openbof3`).
- To preview PR artifacts, point `--previews-dir` and `--engine-dir` at downloaded CI artifacts
  or a sibling `bof3-previews` `dist/` build, then check `/`, `/p/<slug>/`, `/studio/`, `/play/`,
  `/api/v1/health`, `/api/v1/capabilities`, and `/api/v1/engines` for zero 404s or console errors.
- Whenever a change alters HTTP/WebSocket contracts, dynamic OG injection, capabilities, or
  engine layering, link the paired `bof3-previews` PR under `## Links` in the PR description.

## Rules

- Work in a dedicated topic branch and worktree under `../bof3-studio-<topic>` (never under
  `/tmp`, which is RAM-backed `tmpfs` on Linux); run `git config --local core.fsmonitor false` in
  each worktree and never edit a shared `main` checkout directly.
- Never commit game data, disc images, extracted assets, local paths, or build output. Use
  synthetic fixtures in tests.
- Visual or UI rendering changes require matched proofs in `bof3-previews`: compact
  `>= 1280x720` `+faststart` H.264/AAC MP4 (`<= 3.5 MB`) using original engine `--audio-out` audio
  only (never synthetic audio; `-an` only when genuinely silent) plus lossless WebP stills and 2x
  crops, zero redundant GIFs, and never `bof3-status`.
- Apply Boy Scout cleanup: delete dead or redundant files, tests, and scripts; avoid standalone
  wrapper scripts when existing `Makefile` or Cargo targets suffice.
- Retail game fixes belong in `bof3-decomp` `main` via pull request first, then sync through
  `bof3-decomp` `enhanced`. Mods target Enhanced; pack sources live in `bof3-modpacks` and
  releases in `bof3-mods`.
- Keep prose in present tense with sentence-case headings and one fact per home. Use zero em
  dashes, zero en dashes, zero spaced double-hyphens, and zero AI co-author trailers. Never amend,
  force-push, or rewrite shared history.
