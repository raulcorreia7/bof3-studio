# Contributing to Studio

Studio builds `bof3-studio-server`, the HTTP and WebSocket server for previews, disc and VFS byte-range streaming, and Studio authoring.

## Workspace and branches

- Work in an isolated topic branch and Git worktree:

  ```sh
  git worktree add ../bof3-studio-<topic> -b <topic>
  ```

- Retail fixes land in `bof3-decomp` `main` first, then sync into ports.
- Mods target Enhanced; pack sources live in `bof3-modpacks` and releases in `bof3-mods`.
- Run `dprint check` and `make check` before opening or updating a pull request.

## Releases

Studio does not publish versioned crate releases yet. When releases begin, group user-visible changes into meaningful batches rather than one-change patches, unless an urgent security, data-loss, or regression fix requires an immediate cut.

## Engineering rules

- Keep module boundaries explicit; avoid hidden cross-layer calls and shared mutable globals.
- Use shallow interfaces, compact parameter structs, composition, and typed `thiserror` errors.
- Delete dead code and wrappers instead of adding compatibility layers.
- Write small, deterministic tests against synthetic fixtures; never commit game data or local paths.
