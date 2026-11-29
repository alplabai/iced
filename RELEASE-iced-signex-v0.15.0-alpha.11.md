# iced-signex-v0.15.0-alpha.11

**Tag target:** the `signex` merge commit of the `dev` -> `signex` release pull request.
**Builds on:** `iced-signex-v0.15.0-alpha.10`.

alplabai's fork of iced for Signex: upstream iced master (0.15.0-dev) plus cherry-picked upstream PRs and fork fixes. See `FORK.md` for the full list; every fork change below has its own entry there.

No upstream sync since alpha.10 (still `98bd48fe0`). winit stays at `alplabai/winit` `cb4f2acd`, and the wgpu family stays at `alplabai/wgpu` `e738655e`.

## Pinning this release in Signex

Same as alpha.10: besides the iced crates, keep the workspace `[patch.crates-io]` entries for `wgpu`, `wgpu-core`, `wgpu-core-deps-*`, `wgpu-hal`, `wgpu-types`, `wgpu-naga-bridge`, `naga` and `naga-types` (all `alplabai/wgpu` at `e738655e`), and check that `cargo tree -i wgpu-hal` shows the `alplabai/wgpu` git source.

## Fixed

- **macOS: the unscaled last frame survives a reconfigure (#151, #152)** — the Metal layer's `contentsGravity` is set after every `Surface::configure` instead of once when the surface is created. The `SurfaceScalingMode` prototype for gfx-rs/wgpu#10196 writes `kCAGravityResize` on every configure under `Auto`, which would bring back the resize stretch of #132 silently once iced moves to a wgpu with that change. **Signex:** nothing changes with today's wgpu; the #2848 fix on macOS no longer depends on wgpu leaving the gravity alone.

## Verification

- **macOS:** #152 by hand on `examples/events`: maximize, restore and edge resize, no zoom.
- **Windows 11 laptop (scale 1.25, DX12), #147:** a scripted `SetWindowPos` run (3 grow/shrink rounds, 3 maximize/restore round trips) gives one `Resized` and one configure per size change, no `Suboptimal`/`Outdated` recovery and no warnings, the same as alpha.9. By hand: very fast edge drags sometimes show thin white strips along the edges (the open part of #111), as on alpha.9.

## Not verified

- **#111 (open):** the white strips during fast edge drags on Windows, and about 450 ms per scripted resize step on this laptop, on alpha.9 and alpha.10 alike.
- **#146, #148, #128:** unchanged from alpha.10.
- **Signex build:** Signex moves to this release in alplabai/signex#2920, which runs the full Signex gate set.
