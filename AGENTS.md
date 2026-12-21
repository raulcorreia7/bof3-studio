# Agent guide

Studio is the asset editor for BOF3 EMI archives. Work in your own branch and worktree; never
use a shared `main` or `enhanced` checkout as a workspace.

## Rules

- Keep boundaries explicit, interfaces shallow, modules small and cohesive, and subsystems
  composable and replaceable at named seams. Use explicit state machines/data tables for editing
  lifecycle, validate extension points, and use simple domain names without unnecessary
  `Bof3`/`BOF3_` prefixes.
- Retail game fixes belong in `bof3-decomp` `main` via pull request first, then sync through
  `bof3-decomp` `enhanced` into the ports.
- Mods target Enhanced; pack sources live in `bof3-modpacks`, releases in `bof3-mods`.
- Never commit game data, disc images, extracted assets, local paths, or build output.
- Run `make check` before reporting done.
