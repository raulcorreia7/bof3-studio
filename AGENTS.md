# bof3-studio agent guide

Single-crate Rust server (`bof3-studio-server`, edition 2024, MSRV 1.100, MITNC-1.0) in `src/`,
`tests/`, and `Dockerfile`, backed by `bof3-studio-core` (from `bof3-tools`). See
[README.md](README.md), [CONTRIBUTING.md](CONTRIBUTING.md), and [docs/server.md](docs/server.md).

## Scope and boundaries

- Routes: `/api/v1/{health,capabilities,studio/*,disc/*,vfs/*,engines,mods/*,slices/*,capture}`,
  `/engines/latest/`, and `/bof3-previews/private/{*path}` (`--public-bind` mounts only read-only
  previews, engines, health, and capabilities).
- Keep local disc, CUE, and mount paths in gitignored `.env`; never commit local or retail paths.
- Send `COOP` and `COEP` only on trustworthy origins (loopback or HTTPS / `X-Forwarded-Proto: https`).
- Send `Cache-Control: immutable` only on hashed assets; serve mutable media with
  `public, no-cache` and a strong `ETag` (`304 Not Modified`).
- Retail fixes land in `bof3-decomp` `main` first; mods target Enhanced; pack sources live in
  `bof3-modpacks` and releases in `bof3-mods`.

## Rules and checks

- Write plain, concise text in docs, comments, and PRs. Skip filler and unnecessary jargon; use
  exact domain terms when they add precision.
- Fix root causes with zero shims or `#[allow]` waivers. Use typed `thiserror` errors, keep
  complexity below 25 (soft target 15), and test observable behavior with synthetic fixtures only.
- Work in an isolated branch and worktree outside `/tmp` (`git config --local core.fsmonitor false`);
  remove it after merge. Link paired `bof3-previews` PRs when HTTP or WebSocket contracts change.
- Run `dprint check`, `make check`, `cargo build --release --workspace --locked`,
  `cargo test --release --workspace --locked --all-features`, and `ripwire --quality-delta`.
- Use zero AI co-author trailers, zero em or en dashes, zero spaced double-hyphens, and no private
  names or retail data. Never amend or force-push shared history.
