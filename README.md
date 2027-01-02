# BOF3 Studio

**BOF3 projects:** [Decompilation](https://github.com/raulcorreia7/bof3-decomp) · [Classic](https://github.com/raulcorreia7/bof3-classic) · [Enhanced](https://github.com/raulcorreia7/bof3-enhanced) · [Downloads](https://github.com/raulcorreia7/bof3-downloads)
[Tools](https://github.com/raulcorreia7/bof3-tools) · [Player](https://github.com/raulcorreia7/bof3-player) · [Studio](https://github.com/raulcorreia7/bof3-studio) · [Mod packs](https://github.com/raulcorreia7/bof3-modpacks) · [Mod releases](https://github.com/raulcorreia7/bof3-mods) · [OpenBOF](https://github.com/raulcorreia7/openbof3) · [Wiki](https://github.com/raulcorreia7/bof3-wiki) · [Status](https://github.com/raulcorreia7/bof3-status)

Studio builds `bof3-studio-server`, the single-origin Rust Axum server for *Breath of Fire III* previews, WebAssembly engine streaming, disc and VFS byte-range serving, and headless Studio authoring (`/api/v1/studio/*`, backed by `bof3-studio-core` in [BOF3 Tools](https://github.com/raulcorreia7/bof3-tools)). [License](LICENSE) · [Notice](NOTICE)

## Run locally

```sh
cargo run --locked -p bof3-studio-server -- \
  --previews-dir previews \
  --engine-dir engines \
  --workspace workspace \
  --slices-dir slices \
  --mods-dir mods \
  --vfs-dir vfs \
  --disc image.bin
```

All flags are optional. With no flags, the server binds `127.0.0.1:8080` with no authentication. Keep inputs private, run only trusted previews and engine builds, and put remote access behind authenticated HTTPS.

Build the [Studio web interface](https://github.com/raulcorreia7/bof3-previews) and pass its `dist/` directory to `--previews-dir`. Comparison links live at `/p/<slug>/`, browser play at `/play/`, and field editing at `/studio/engine/` when a native editor host is attached.

See [docs/server.md](docs/server.md) for the full HTTP, WebSocket, dual-listener, slice, disc, VFS, mod pack, capture, and native authoring contract.

For standalone CLI workflows and the optional desktop window (`bof3-edit`), use [BOF3 Tools](https://github.com/raulcorreia7/bof3-tools). Game data stays outside Git. Extract a disc with `bof3 disc extract` from BOF3 Tools.

## Preview changes

Run a single-origin preview with a built `bof3-previews` site and one or more WebAssembly engine bundles:

```sh
cargo run --locked -p bof3-studio-server -- \
  --previews-dir ../bof3-previews/dist \
  --engine-dir engines \
  --data-dir data
```

- `--engine-dir` (`BOF3_ENGINES_DIR`) mounts every subdirectory containing `index.html` under `/engines/<name>/`.
- `--default-engine <name>` (`BOF3_DEFAULT_ENGINE`) selects the target of `/engines/latest/`.
- `--read-only` (`BOF3_READ_ONLY=true`) mirrors public edge restrictions.
- Check `/`, `/p/<slug>/`, `/studio/`, `/play/`, `/api/v1/health`, `/api/v1/capabilities`, and `/api/v1/engines` on `http://127.0.0.1:8080`.
- When a change alters HTTP or WebSocket contracts, Open Graph routes, or engine discovery, link the matching `bof3-previews` PR under `## Links`.

## Development

`bof3-studio-server` lives at the repository root (`src/`, `tests/`, `Dockerfile`) and pins `bof3-studio-core` and `bof3-studio-schema` to an exact `bof3-tools` commit in `Cargo.toml`.

`make check` runs `cargo fmt --all --check`, Clippy with `-D warnings`, `cargo deny --locked check`, and the workspace tests. Use the Rust toolchain in `rust-toolchain.toml`. No Vulkan SDK or display server is required.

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

MITNC-1.0 (`LicenseRef-MITNC-1.0`). See [LICENSE](LICENSE) and [NOTICE](NOTICE).

[Contributing](CONTRIBUTING.md) · [Agent guide](AGENTS.md)
