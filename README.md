# BOF3 Studio

**BOF3 projects:** [Workspace](https://github.com/raulcorreia7/bof3) · [Decompilation](https://github.com/raulcorreia7/bof3-decomp) · [Classic](https://github.com/raulcorreia7/bof3-classic) · [Enhanced](https://github.com/raulcorreia7/bof3-enhanced) · [Downloads](https://github.com/raulcorreia7/bof3-downloads)
[Tools](https://github.com/raulcorreia7/bof3-tools) · [Player](https://github.com/raulcorreia7/bof3-player) · [Studio](https://github.com/raulcorreia7/bof3-studio) · [Mod packs](https://github.com/raulcorreia7/bof3-modpacks) · [Mod releases](https://github.com/raulcorreia7/bof3-mods) · [OpenBOF](https://github.com/raulcorreia7/openbof3) · [Wiki](https://github.com/raulcorreia7/bof3-wiki) · [Status](https://github.com/raulcorreia7/bof3-status) · [Remaster toolkit](https://github.com/raulcorreia7/bof3/tree/main/remaster-assets)

Studio builds `bof3-edit`, the desktop editor for *Breath of Fire III* game data, extracted from
BOF3 Tools at `8bdcf1a`. It reads an extracted disc and writes your edits and rebuilt archives to a
separate project folder. [Tools source](https://github.com/raulcorreia7/bof3-tools/tree/8d948f5291477c5dd3bd4280ecb9deeb576d58a3) · [License](LICENSE) · [Notice](NOTICE)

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
`gui/rebof3-editor`. The shared crates pin Tools at `8d948f5`, and the Player dependencies keep the
extraction pin.

`make check` runs formatting, Clippy, dependency and layer checks, and the existing editor tests.
With no retail inputs, data-dependent tests report skips. To require them, set `BOF3_DISC_DIR` to
the extracted disc and `BOF3_DISC_IMAGE` to its CUE file, then run `make check-retail`.

### Rollback

Build `bof3-edit` in the original Tools checkout at `8bdcf1ad72ca36719d61d9af21cce2a9d10534b8` with
`make build` and launch `bin/bof3-edit` there. Keep a copy of the project directory before
switching binaries.

## Requirements

Use the Rust toolchain in `rust-toolchain.toml`. On Linux, GPUI needs a display and a Vulkan driver.
[Tools desktop requirements](https://github.com/raulcorreia7/bof3-tools/blob/8d948f5291477c5dd3bd4280ecb9deeb576d58a3/README.md#requirements)

## License

MIT. See [LICENSE](LICENSE) and [NOTICE](NOTICE).
