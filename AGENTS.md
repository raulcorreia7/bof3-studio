# Agent guide

Studio is the asset editor for BOF3 EMI archives. Work in your own branch and worktree; never
use a shared `main` or `enhanced` checkout as a workspace.

## Rules

- Retail game fixes belong in `bof3-decomp` `main` via pull request first, then sync through
  `bof3-decomp` `enhanced` into the ports.
- Mods target Enhanced; pack sources live in `bof3-modpacks`, releases in `bof3-mods`.
- Follow [CONTRIBUTING.md](CONTRIBUTING.md) for engineering rules and checks.
- Never commit game data, disc images, extracted assets, local paths, or build output.

## UI, separation of concerns, and verification

- **Creator-first native UI:** Keep Studio approachable for non-technical creators with WCAG
  `>= 4.5:1` contrast (AAA option), XAG 101/102 non-color focus indicators, SMPTE safe zones, and
  `<= 100ms` zero-lockout interruptible feel. Never stretchy (1:1 uniform square-pixel aspect,
  aspect-aware clamped bounds) and never boxy (soft radii, layered translucent surfaces, delicate
  hairlines, generous whitespace, crisp focus pills). Provide iterative selectable options for
  layout density (`Modern`, `Compact`, `Handheld`, `Classic`), themes, motion feel (`Instant`,
  `Crisp`, `Fluid`), and compare behaviors, plus compact Live Preview (`<= 27%` drawer, A/B split
  compare, dirty-draft "Apply display changes? [Yes / No]" confirmation).
- **Separation of concerns and library-first zero sprawl:** `bof3-status` owns status only;
  `bof3-previews` owns visual previews. Prefer `egui`, `eframe`, `rg`, `fd`, `ast-grep`, and
  existing `Makefile`/Cargo targets over custom wrappers; actively delete dead wrappers, duplicate
  tests, and bloat when touching an area.
- **Shift-left verification:** Turn every escaped bug or visual defect into a permanent regression
  test, verify claims empirically, report caveats honestly, and omit AI co-author trailers, em/en
  dashes, spaced double-hyphen separators, and private runner names.
- **Visual, asset, and UI PR evidence:** Every PR touching visuals, shaders, lighting, shadows,
  water, particles, assets, or native UI must use `## Summary` / `## Visual Proof` /
  `## Verification`, publish allowlisted visual proof to `raulcorreia7/bof3-previews` (never
  `bof3-status`) with HTTP-200 verified raw URLs in the PR body, include before/after lossless WebP
  comparisons (with 2x crops and shareable track links), cover setting/aspect/quality permutations
  (`4:3`, `16:10`, `16:9`, `21:9`/`4:1`, presets, Vanilla 0-LSB control checks), and include
  silent looping MP4/GIF shorts (`<= 1.5 MB`, `-an -movflags +faststart`) for animated, motion,
  water, battle, or UI-feel changes.
