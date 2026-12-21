# Agent guide

Studio is the asset editor for BOF3 EMI archives. Work in your own branch and worktree; never
use a shared `main` or `enhanced` checkout as a workspace.

## Rules

- Retail game fixes belong in `bof3-decomp` `main` via pull request first, then sync through
  `bof3-decomp` `enhanced` into the ports.
- Mods target Enhanced; pack sources live in `bof3-modpacks`, releases in `bof3-mods`.
- Follow [CONTRIBUTING.md](CONTRIBUTING.md) for engineering rules and checks.
- Never commit game data, disc images, extracted assets, local paths, or build output.
