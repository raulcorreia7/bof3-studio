# bof3-studio agent guide

`bof3-studio` is a single-crate Rust workspace (edition 2024, MSRV 1.100, MITNC-1.0) containing the
unified Axum HTTP/WebSocket streaming, preview, and Studio authoring server. Read [README.md](README.md),
[CONTRIBUTING.md](CONTRIBUTING.md), and [server/bof3-studio-server/README.md](server/bof3-studio-server/README.md).

## Scope and architecture

- `server/bof3-studio-server` owns `/api/v1/health`, `/api/v1/capabilities`, `/api/v1/studio/*`
  (including `/api/v1/studio/engine/ws` binary `B3FR` frames and `/api/v1/studio/engine/events`
  SSE via `bof3-studio-core`), `/api/v1/disc/{info,range,bin}`, `/api/v1/vfs/{index,file}`,
  `/api/v1/engines`, `/engines/latest/`, `/api/v1/mods/{list,pack/path}`,
  `/api/v1/slices/{id}/{manifest,state}`, `/api/v1/capture`, and isolated
  `/bof3-previews/private/{*path}`.
- Keep local disc, CUE, and mount paths in gitignored `.env`; never commit local or retail paths
  into `compose.yaml` or tracked files. Scope `COOP`/`COEP` headers strictly to trustworthy
  origins (loopback plus HTTPS or `X-Forwarded-Proto: https`) so plain HTTP LAN access stays free
  of console errors. Set `Cache-Control: immutable` only on content-hashed assets; serve mutable
  media with `public, no-cache` and a strong `ETag` supporting `304 Not Modified`.
- `bof3-studio-core` (public in `bof3-tools`) owns transport-agnostic Studio core. Persistent disc
  and folder cache: shared OPFS `bof3-disc-cache/v1/manifest.json` (chunked streaming, zero-prompt
  `File.slice()` for Chrome, Firefox, Safari, Mobile), IndexedDB `bof3-web-handles` fallback, and
  remembered last-disc path in desktop TOML. Retail fixes land in `bof3-decomp` `main` via PR, then
  `enhanced`; mods target Enhanced, packs live in `bof3-modpacks`, releases in `bof3-mods`.

## Engineering and craft rules

- Follow the fleet axes: Axis 2 (rendering, shaders, color science), Axis 3 (1:1 UI and game
  feel), Axis 4 (Rust backends and CLI), Axis 5 (web and previews), and Axis 6 (decomp, DevRoom,
  QA).
- Fix root causes only: zero workarounds, slop, duplication, or symptom patches. Use shallow
  interfaces and deep implementations, strict SRP and OS/core separation, clean forward-declared
  interfaces with implementations in translation units, compact parameter structs, named
  constants/enums (zero magic numbers), organic domain names, and obvious names (`zip`).
- Keep complexity low: CCN soft <=15 and hard <25. Prefer libraries and native tools first: Axum on Tokio, Svelte 5 and shadcn-svelte, Slang, SDL3, RmlUi,
  rg, fd, ast-grep, ripwire, mold/lld, ccache, and ninja. Prefer CLI switches over env vars; `--help`
  states purpose, switches, defaults, and runnable examples; errors name the next action.
- Apply aggressive zero-sprawl ablation: delete dead code, redundant scripts, wrapper tools, and
  low-value, tautological, or mock-heavy unit tests. Keep tests lean, fast, and behavioral; use
  synthetic fixtures only and never commit game data, disc images, extracted assets, local paths,
  or build output.
- **Instant tools pillar:** use mold/lld, ccache/sccache, ninja, yyjson, ankerl::unordered_dense, Wuffs,
  BLAKE3 (<100ms warm cook cache), Google Highway SIMD, blaze, cargo-nextest, rayon, memmap2, Svelte 5,
  Vite/esbuild, rg, fd, ast-grep, ripwire, dprint, ruff, uv, and OPFS random-access `File.slice()`; never
  ship slow custom or Python wrappers when a faster native library or tool exists.
- Keep served engines compatible with 0-bug WASM builds (`-Wl,--fatal-warnings`) and scriptable
  DevRoom flows (`--dev-script`, `capture_all_spells`). Visual authoring and preview routes
  preserve 1:1 retail fidelity and subtle hue-faithful craft: real disc textures and unchanged
  authored palette colors. Crystals (Chrysm veins, Plant 049 prism, Dauna Area 024 giant crystal,
  shards, Dragon Genes) use subtle, reactive, strictly hue-locked emissive glow and dielectric
  Fresnel sheen with hue angle delta <= 2 degrees (never flat zero-emission or green/white
  washout). The RmlUi UI port is entirely 1:1 in behavior, look, sound, and feel to all original
  BOF3 UI, HUD, and menus (navigation, cursor cadence, authentic SPU SFX, real disc textures,
  CLUTs, layout proportions), with modern capabilities cleanly layered on top:
  resolution-independent from 4:3 to 32:9 and 1280x800, accessible, moddable, and flexible.
- Write present-tense prose in developer voice: sentence-case headings, one fact per home, zero
  em dashes, en dashes, or spaced double-hyphens; comments state only contracts, sources, or
  constraints.

## Previewing changes and PR previews

- Build with `cargo build --locked -p bof3-studio-server`, then run single-origin local previews
  with `bof3-studio-server --previews-dir <dist> --engine-dir <engines>` (add `--read-only` to
  test public edge guards, `--default-engine <name>` when verifying multi-engine layouts such as
  `bof3-enhanced` alongside `openbof3`, and `--data-dir <dir>` when verifying Studio inputs).
  Automated CI publishes a PR preview summary and artifact; run `make preview-pr PR=<N>` for the
  canonical bundle.
- Preview PR artifacts by pointing `--previews-dir` and `--engine-dir` at downloaded CI artifacts
  or a sibling `bof3-previews` `dist/` build, then verify `/`, `/p/<slug>/`, `/studio/`, `/play/`,
  `/api/v1/health`, `/api/v1/capabilities`, and `/api/v1/engines` have zero 404s or console errors.
- Public preview data lives in [bof3-previews](https://raulcorreia7.github.io/bof3-previews/) as
  `public/previews/site.json`, `public/previews/catalog.json`, and track manifests (`schema: 1`,
  `share.summary`, `share.og`, declarative `repro`) with zero code edits. When a change alters
  HTTP/WebSocket contracts, dynamic OG injection, capabilities, or engine layering, link the
  paired `bof3-previews` PR under `## Links`.
- Visual or UI rendering changes require matched proofs in `bof3-previews` (never `bof3-status`):
  compact `>= 1280x720` `+faststart` H.264/AAC MP4 (`<= 8 MB`, 6-12s) capturing the full narrative
  arc (Before: calm lead-in or telegraph; During: complete cast, action, and impact; After: damage
  numbers, hit-recoil, particle dissipation, camera or light settle) with original engine
  `--audio-out` audio only (no synthetic audio; `-an` only when genuinely silent), lossless WebP
  stills and 2x crops, and zero redundant GIFs. Keep retail data, disc images, private repository
  or runner names, and local paths out of previews and public Git.

## Worktrees, verification, and PR hygiene

- Work in a dedicated topic branch and worktree outside `/tmp` (for example
  `../bof3-studio-<topic>`), set `git config --local core.fsmonitor false`, never edit shared
  `main` directly, and remove the worktree after merge.
- Iterate with `blaze check`, `blaze test`, and `blaze build`. Before finishing run `make check`
  (`cargo fmt --all --check`, clippy `-D warnings` across `--workspace --all-targets --locked`,
  `cargo deny --locked check`, `python3 tools/check-layers.py`, workspace tests) and
  `cargo build --release --locked` (`cargo test --release` for release behavior). Retail tests
  skip without `BOF3_DISC_DIR` or `BOF3_DISC_IMAGE`; `make check-retail` fails on skips.
- Shift left with `ripwire --quality-delta`; prefer consolidated PRs over micro-PRs, allow
  max-speed hotfixes only for urgent production failures with immediate follow-up tests, and use
  independent visual and adversarial QA for visual, rendering, UI/UX, and adversarial checks.
- Author commits and PRs naturally as the repository owner with concrete evidence (commands,
  pass/skip/fail counts, sanitizer or benchmark results), zero AI co-author trailers, zero em/en
  dashes, zero spaced double-hyphens, and never amend or force-push shared history. Keep public
  repositories free of private repository/runner names, local paths, and retail data.
