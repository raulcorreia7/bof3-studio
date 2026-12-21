# Contributing to Studio

Studio builds `bof3-edit`, the desktop and headless editor for BOF3 archive data.

## Workspace and branches

- Work in your own topic branch and Git worktree, not in a shared checkout of `main` or
  `enhanced`:

  ```sh
  git worktree add ../bof3-studio-<topic> -b <topic>
  ```

- Retail game fixes belong in `bof3-decomp` `main` via pull request first, then sync through
  `bof3-decomp` `enhanced` into the ports.
- Mods target Enhanced; pack sources live in `bof3-modpacks` and releases in `bof3-mods`.
- Run `make check` before reporting done, and describe the behavior and checks in the change.

## Release cadence

Studio has no current versioned releases. When releases are added, accumulate user-visible changes
and cut substantial releases when a meaningful batch is ready; avoid one-change minor or patch
releases unless urgent (security, data loss, or a critical regression). Keep versions and
changelogs coherent per repository.

## Engineering rules

- Keep module boundaries explicit; no hidden cross-layer calls or shared mutable globals.
- Prefer shallow interfaces over deep implementations, data-first inputs, private details, and
  composition over inheritance.
- Keep modules small and cohesive; remove dead code and boilerplate instead of adding layers.
- Make subsystems composable and replaceable at named seams; model editing lifecycle with
  explicit state machines/data tables, validate inputs, and use plain domain-facing names without
  unnecessary `Bof3`/`BOF3_` prefixes.
- Test observable behavior with small deterministic tests; never commit game data or local paths.
