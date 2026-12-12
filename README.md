# BOF3 Studio

Studio builds `bof3-edit`, the GPUI editor extracted from BOF3 Tools at `8bdcf1a`. The `bof3-studio` crate lives in `gui/bof3-studio`, with its earlier history under `gui/rebof3-editor`. Launch it with the same `bof3-edit` command and existing project directory. Its shared crates use that exact Tools revision, and the Player dependencies keep the original Tools extraction pin. [Tools source](https://github.com/raulcorreia7/bof3-tools/tree/8bdcf1ad72ca36719d61d9af21cce2a9d10534b8) · [License](LICENSE) · [Notice](NOTICE)

## Build and run

Use the Rust toolchain in `rust-toolchain.toml`. On Linux, GPUI needs a display and a Vulkan driver. [Tools desktop requirements](https://github.com/raulcorreia7/bof3-tools/blob/8bdcf1ad72ca36719d61d9af21cce2a9d10534b8/README.md#requirements)

```sh
cargo build --locked --bin bof3-edit
cargo run --locked --bin bof3-edit -- /path/to/extracted-disc /path/to/project
```

The extracted disc directory contains `BIN/`. The editor reads the disc directory and writes edits and rebuilt archives to the project directory. Game data stays outside Git.

## Checks

`make check` runs formatting, Clippy, dependency and layer checks, and the existing editor tests. With no retail inputs, data-dependent tests report skips. To require them, set `BOF3_DISC_DIR` to the extracted disc and `BOF3_DISC_IMAGE` to its CUE file, then run `make check-retail`.

## Rollback

Build `bof3-edit` in the original Tools checkout at `8bdcf1ad72ca36719d61d9af21cce2a9d10534b8` with `make build` and launch `bin/bof3-edit` there. Keep a copy of the project directory before switching binaries.
