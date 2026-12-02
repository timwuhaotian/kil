# gpui 0.2.2, as Kil uses it

This is [gpui](https://crates.io/crates/gpui) 0.2.2 (Apache-2.0, see `LICENSE-APACHE`) from
crates.io, with changes of Kil's (a fix for newer Rust, below, and trimmed default features),
as noted below. The root `Cargo.toml` puts it in place of the published
crate with `[patch.crates-io]`. The examples were left out, and so were their `[[example]]`
entries in `Cargo.toml`.

## The manifest change: defaults for a macOS-only fork

Upstream's default features are `font-kit`, `wayland`, `x11`, `windows-manifest`. Kil runs on
macOS only, and the `wayland`/`x11` features enable root-level optional dependencies
(`blade-graphics`, `blade-macros`, `blade-util`, `bytemuck`) — unlike the rest of their dep
lists, which are `cfg`-gated to Linux — so a plain `cargo build` of Kil compiled blade's whole
tree for a renderer whose module is only reached with `macos-blade` or on Linux.
`windows-manifest` only picks build.rs's Windows resource path, which never runs off Windows.

The defaults are now just `font-kit` (the macOS text system's rasterizer).
`crates/kil/Cargo.toml`'s dev-dependencies still enable `test-support`, which re-enables
`wayland`/`x11` (and the blade tree) for test builds — harmless on macOS, and it can't be
avoided: `test-support` lists them.

`image` is `default-features = false` with `bmp`, `gif`, `jpeg`, `png`, `tiff` and `webp` —
exactly the codecs `src/elements/img.rs` and `src/platform.rs`'s clipboard `to_image_data`
decode on macOS (macOS's pasteboard probe tries Png/Jpeg/Tiff/Webp/Gif/Bmp). Upstream's
`default-formats` also pulled `avif` (`ravif` → the `rav1e` AV1 encoder), `exr`, `rayon` and
other codecs nothing in gpui can reach.

Every changed place is marked `Modified for Kil`:

- `Cargo.toml`: `[features] default` and `[dependencies.image]`.

## The change: frames stop while a window has nothing to draw

gpui asks macOS for a frame at every refresh of the display (a `CVDisplayLink`) for as long as
a window is visible, and draws only when something changed. An idle Kil window therefore woke
the main thread 60–120 times a second, which was its whole idle CPU (0.33–0.40 %, DESIGN.md
§6.4, §13). Upstream gpui still works this way.

Now a window that has drawn, presented and run nothing for 8 frames in a row stops its display
link, and starts it again when it becomes dirty, when a callback is scheduled for the next frame
(`on_next_frame`, and with it `request_animation_frame`), or on input (so the scene is still
presented for the second after it, which keeps a ProMotion display from slowing down). The link
is stopped and started, never released, so no late callback can outlive it.

Every changed place is marked `Modified for Kil`:

- `src/platform.rs`: `PlatformWindow::frame_waker` and `pause_frames`, which do nothing by
  default, so only macOS changes.
- `src/platform/mac/window.rs`: the macOS window pauses and resumes its display link, and a
  wake makes the link again if an earlier attempt left none.
- `src/platform/mac/display_link.rs`: `start` and `stop` can be called again (`running` is set
  only once the link started), keeping the
  dispatch source's resumes and suspends paired.
- `src/window.rs`: `WindowInvalidator` wakes the platform when the window becomes dirty; the
  request-frame callback counts idle frames and pauses; `on_next_frame` and `dispatch_event`
  wake it.

The batch's fixes, likewise marked `Modified for Kil`:

- `src/window.rs`: a `notify` during a draw now marks the window dirty instead of being
  dropped — otherwise nothing would draw and a paused link would never wake again. The
  pause-to-first-frame gap, the one half of the ≤1-frame KPI that was unmeasured, is logged
  (`first frame after the display link resumed`) for every wake.
- `src/platform/mac/display_link.rs`: dropping the link resumes the dispatch source before
  cancelling it. A suspended dispatch source cancelled while suspended leaks its few KiB (its
  cancel handler never runs), which is what every closed window, ⌘Tab and layer change did;
  the source is born suspended and `stop` suspends it again, so the drop's resume is always
  exactly the one owed.

Besides, `src/taffy.rs` types two float literals (`0.0_f32`, `1.0_f32`): as a path dependency
gpui's warnings show, and Rust 1.94 warns that the untyped ones will become an error.

## The change: shaped lines share the text they were given

GPUI's line-layout cache is keyed on the text (its bytes), the font size and the font runs, so
re-shaping an unchanged line hits it. `WindowTextSystem::layout_line` still wrapped `&str` into
a fresh `SharedString` before asking the cache, though — an allocation per call even on a hit.
Kil's terminal calls `shape_line` on every row of a pane whenever any part of it changes, and a
full-screen TUI changes most rows per frame, so that allocation was paid hundreds of times a
frame (DESIGN.md §5.3).

Now `shape_line` lays out through `layout_shared`, which signs the cache with the caller's
`SharedString`: a hit allocates nothing, and a miss clones one `Arc` instead of copying the
text. The font-run building moved into `extend_font_runs`, so both entry points still key the
layout cache on the same font, color, underline and strikethrough boundaries. The changed places
are marked `Modified for Kil`:

- `src/text_system.rs`: `layout_shared`, `extend_font_runs`, and `shape_line` calling it.

## The change: a cached view is rebuilt only when it is notified

`AnyView::cached` documents that a view's previous layout and paint are recycled unless the
view itself was notified, or `Window::refresh` asked for everything to be rebuilt. The code
did more: while *any* view rebuilt its element it set `window.refreshing`, so every view
nested under it missed its cache and rebuilt too — a cached child was at the mercy of its
parent's redrawing. Kil puts every sidebar row behind its own cached view
(`Workspace::row_cache`), rebuilt only when the row's input changes; with the cascade in
place the rows rebuilt whenever the sidebar did, which is every frame of every animation.

Now a view rebuilding its element no longer sets `window.refreshing`: nested views keep
their caches and re-render when notified, as the docs promise. `Window::refresh()` still
sets the flag for the whole frame, so a global refresh still rebuilds everything. Kil's
views are entity-backed and draw only from their own state, so none of them depends on
rebuilding with its parent.

Every changed place is marked `Modified for Kil`:

- `src/view.rs`: `AnyView`'s prepaint and paint no longer wrap the rebuild in
  `window.refreshing`.

What the cascade also guaranteed: a cached view replays the ranges it recorded in the frame
it was last drawn, and those index *that* frame alone. A view replayed whole inside its cached
parent (a row while the sidebar replays) keeps its element state but is never visited, so its
ranges go stale; when the parent next rebuilds, the row would replay indices of a frame two
draws back — out of bounds (the `reuse_layouts` slice panic Kil 0.1.1 crashed with) or, worse,
in bounds and someone else's primitives, input handlers and dispatch nodes. Now every cached
view stamps the frame its ranges belong to and replays them only in the very next frame;
otherwise it rebuilds. A row therefore re-renders once on the first sidebar rebuild after a
quiet frame, and replays on every frame after that.

- `src/window.rs`: `drawn_frames`, counted at the end of every `draw`.
- `src/view.rs`: `AnyViewState::drawn_in`, set when the ranges are recorded and checked
  before they are replayed.

The cascade also stood in for a missing cache key: painting bakes the element opacity into
every primitive, and a view's key (bounds, content mask, text style) never said which opacity
its drawing was made at. A tab fades in by its opacity, so a pane drawn in the fade's first,
nearly transparent frame replayed that drawing for good — an idle shell stayed blank until a
click redrew it. Now a div applies its opacity during prepaint as well as paint (as it already
did its text style and content mask), and the cached view's key includes it: a fading pane
draws again each frame of the fade and replays once it holds still.

- `src/elements/div.rs`: `Interactivity::prepaint` runs under `with_element_opacity`.
- `src/view.rs`: `ViewCacheKey::opacity`.

## The change: a window says whether it is showing

Kil pauses work that only feeds what a window shows (its memory figures, DESIGN.md §5.2) while
the window is minimized or wholly covered. macOS keeps that fact on the window — the same
occlusion state that stops the display link above — but gpui never surfaced it.

Every changed place is marked `Modified for Kil`:

- `src/platform.rs`: `PlatformWindow::is_visible`, next to `is_active`.
- `src/platform/mac/window.rs`: answers from `occlusionState`, the display link's own criterion.
  A minimized window is occluded, so it answers `false` for both cases.
- `src/platform/linux/wayland/window.rs`, `src/platform/linux/x11/window.rs`,
  `src/platform/windows/window.rs`, `src/platform/test/window.rs`: answer `true` — only macOS
  reports occlusion.
- `src/window.rs`: `Window::is_visible` forwards to the platform window.

## The trade-off: idle wins over ProMotion's refresh rate

A stopped display link lets the display drop its refresh rate — a ProMotion panel falls back
from 120 Hz when nothing presents. So the first frame after an idle window wakes can arrive a
vsync late, and while the window sits idle it is no longer holding the panel at 120 Hz. The
opposite cost — keeping the link alive at every refresh — was the window's whole idle CPU
(0.33–0.40%, DESIGN.md §6.4). *Decision:* idle costs nothing, the one frame after a wake is
accepted, and input, a scheduled frame, and one second of presenting after input keep the rate
up where a human could notice it. The pause-to-first-frame gap is logged, so the cost stays
measurable.

## Updating gpui

Copy the new version's crate from `~/.cargo/registry/src/*/gpui-<version>` here, without
`examples/` and its `[[example]]` entries, and carry the changes over by searching the old copy
for `Modified for Kil` — including the two in `Cargo.toml` (`[features] default` and
`[dependencies.image]`). Then measure idle CPU again as DESIGN.md §6.4 describes.
