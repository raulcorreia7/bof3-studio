# BOF3 Studio

**BOF3 projects:** [Decompilation](https://github.com/raulcorreia7/bof3-decomp) · [Classic](https://github.com/raulcorreia7/bof3-classic) · [Enhanced](https://github.com/raulcorreia7/bof3-enhanced) · [Downloads](https://github.com/raulcorreia7/bof3-downloads)
[Tools](https://github.com/raulcorreia7/bof3-tools) · [Player](https://github.com/raulcorreia7/bof3-player) · [Studio](https://github.com/raulcorreia7/bof3-studio) · [Mod packs](https://github.com/raulcorreia7/bof3-modpacks) · [Mod releases](https://github.com/raulcorreia7/bof3-mods) · [OpenBOF](https://github.com/raulcorreia7/openbof3) · [Wiki](https://github.com/raulcorreia7/bof3-wiki) · [Status](https://github.com/raulcorreia7/bof3-status)

Studio builds `bof3-edit`, the desktop editor for *Breath of Fire III* game data, using the
pinned BOF3 Tools revision. It reads an extracted disc and writes your edits and rebuilt archives
to a separate project folder. [Tools source](https://github.com/raulcorreia7/bof3-tools) · [License](LICENSE) · [Notice](NOTICE)

## Modders

```sh
cargo build --locked --bin bof3-edit
cargo run --locked --bin bof3-edit -- /path/to/extracted-disc /path/to/project
```

The extracted disc directory contains `BIN/`. Launch it with the same `bof3-edit` command and an
existing project directory. Game data stays outside Git. To extract a disc, use `bof3 disc extract`
from [BOF3 Tools](https://github.com/raulcorreia7/bof3-tools).

## Developers

The `bof3-studio` crate lives in `gui/bof3-studio`, with its earlier history under
`gui/rebof3-editor`. The shared crates pin the Tools and Player revisions in `Cargo.toml`.

`make check` runs formatting, Clippy, dependency and layer checks, and the existing editor tests.
With no retail inputs, data-dependent tests report skips. To require them, set `BOF3_DISC_DIR` to
the extracted disc and `BOF3_DISC_IMAGE` to its CUE file, then run `make check-retail`.

### Alternative build

[BOF3 Tools](https://github.com/raulcorreia7/bof3-tools) also builds `bof3-edit` from its own
`gui/bof3-studio` copy (`make build` links it into `bin/`) and ships it in its release archives.
Keep a copy of the project directory before switching binaries.

## Requirements

Use the Rust toolchain in `rust-toolchain.toml`. On Linux, GPUI needs a display and a Vulkan driver.
[Tools desktop requirements](https://github.com/raulcorreia7/bof3-tools#requirements)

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

CC0-1.0. See [LICENSE](LICENSE) and [NOTICE](NOTICE).

[Contributor workflow and engineering rules](CONTRIBUTING.md) · [Agent guide](AGENTS.md)
