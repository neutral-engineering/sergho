# sergho plan

Status: draft v1, 2026-09-03, research complete. The full research reports are
in `docs/research/` (`servo-embedding.md`, `prior-art-and-crates.md`,
`ghostty-terminal.md`); the durable conclusions are folded in here. Those
reports were written by research agents and contain file:line references into
the crate sources and measured numbers from this machine.

## 0. What sergho is

A terminal web browser. Servo (`servo` 0.5.0 from crates.io, i.e. libservo) does
fetching, layout, script and painting headlessly. We read back each frame as an
RGBA buffer and draw it into the terminal. Ghostty is the target terminal: we run
*inside* it as a TUI program and use the protocols it implements. TUI chrome
(URL bar, status line, later tabs) is ratatui. History and settings are SQLite
via diesel. Single binary.

### The xterm-ghostty question, answered

`xterm-ghostty` is only Ghostty's `TERM` name and terminfo entry. There is
nothing to "implement". What we do instead:

- Detect Ghostty at runtime (XTVERSION / DA1 / XTGETTCAP probes, plus
  `TERM`/`TERM_PROGRAM` as hints) rather than trusting terminfo alone, since
  tmux rewrites `TERM`.
- Use Ghostty's advanced protocols when present, and degrade gracefully when
  not. The verified inventory is in section 8.
- libghostty / libghostty-rs are **not needed** to render a browser inside
  Ghostty. libghostty is a *consumer* of escape sequences (a terminal
  emulator core); sergho is a *producer*. There is no Linux surface or
  renderer embedding in the released library, and the installed copy does not
  even ship `terminal.h`. libghostty-rs is actively maintained but pre-1.0.
  The one real use today is as a test oracle: feed our escapes through its
  parsers in unit tests. Zig therefore stays optional for now.

## 1. Decisions taken so far

| Area | Decision | Why |
|---|---|---|
| Engine | `servo = "=0.5.0"` (pin exact; 0.x churns monthly) | Builds on stable rustc 1.98.1 in 4m20s with prebuilt SpiderMonkey, zero warnings |
| Servo features | `default-features = false`, features `baked-in-resources`, `bundled_freetype`, `js_jit` | `js_jit` off silently triggers a 20-60 min from-source SpiderMonkey build. `clipboard` dropped, we do OSC 52 ourselves. Needs one verification build |
| Rendering, primary | Servo framebuffer -> Kitty graphics over POSIX shared memory (`t=s`, `f=32`), one image id, **Unicode placeholder placement (`U=1`)** created once, frames paced to 30 per second by default (configurable, 60 later if wanted) | Measured against this Ghostty at 1400x600: ~610 fps for U=1, ~660 fps for a normal placement, our side ~1.6 ms per frame. Normal placements froze and then vanished after a fast retransmit burst; U=1 survived every burst. U=1 also works through tmux passthrough, is stable across Ghostty 1.3 and 1.4 retransmit semantics, and lets ratatui own the page area as ordinary cells |
| Rendering, fallback | Cell renderer: half-block, quadrant, sextant or octant glyphs with 24-bit fg/bg | Measured 241 fps for a full repaint. Ghostty draws every block glyph from its internal sprite font, so it is font independent. No Rust chafa exists, so hand-roll |
| tmux | Graphics mode requires a bare Ghostty window. Under tmux, fall back to cells | Passthrough does carry images, but tmux drops key release events and pixel mouse, and those are the input model, not cosmetics |
| Text/reader mode | Deferred. Not via accesskit | Servo's accesskit tree has no link URLs, no boxes, no form controls, no heading levels, and only rebuilds on navigation. Use `evaluate_javascript` extraction later |
| TUI | ratatui 0.30 + crossterm 0.29 | crossterm has Kitty keyboard flags, key release, sync output (2026), bracketed paste, focus events. Missing: pixel mouse (1016), mode 2048, DECRQM, XTVERSION and reliable pixel window size, so those probes and parsers are hand-rolled. Verify crossterm's release-event parsing early; if it gets in the way, own the input parser too |
| Image widget | Hand-roll the Kitty graphics escapes | ratatui-image 11 re-encodes per change and its own docs push encoding to a worker; a browser frame loop wants control of transfer medium, placement ids, deletion and dirty rects |
| Data | `diesel = { version = "2.3", features = ["sqlite"] }` + `diesel_migrations` | Servo already links libsqlite3-sys 0.36 with bundled SQLite; diesel's bound `>=0.17.2, <0.39` unifies onto it. No extra pin. CI check: `cargo tree -i libsqlite3-sys` |
| Threading | Everything on the main thread for milestone 1: Servo, GL context, pixel readback, shm write, terminal I/O. No worker thread | Everything in libservo is `Rc` and `!Send`; Servo runs its own script/layout/net/paint threads plus a 120 Hz refresh timer. The shm path costs ~1.6 ms per frame on our side, so a worker only pays off for the zlib wire fallback later |

## 2. Architecture

```
main loop (main thread)
  poll(tty, Servo waker) -> input::translate -> ServoHost::send_*
  ServoHost::spin(), then render() at most --fps times a second
  ui::draw (ratatui chrome) + renderer.draw(frame, page_area)
```

Modules for milestone 1:

- `servo_host` — headless Servo. `new(url, px_size)`, `pump() -> bool`,
  `frame() -> Option<&RgbaImage>`, `resize`, `load`, `reload`, `go_back`,
  `send_key`, `send_char`, `send_mouse`, `scroll_by_rows`, `scroll_to_top/bottom`,
  `set_page_zoom`. Delegate implements only `notify_new_frame_ready`
  (sets dirty; `render()` paints) and `notify_crashed`. Holds no `Rc`
  cycle. A full sketch with file:line references is in
  `research/servo-embedding.md` section 9.
- `term::caps` — capability probe at startup, every step with a timeout,
  because Ghostty answers nothing at all for unknown XTGETTCAP capabilities
  and tmux silently swallows unwrapped sequences:
  1. XTVERSION (`CSI > 0 q`). Reply names `ghostty` or `tmux`. This beats
     `$TMUX` and the `GHOSTTY_*` variables, which children inherit even inside
     tmux. Under tmux, repeat the query wrapped in passthrough to learn the
     outer terminal.
  2. Kitty graphics probe (`a=q` with a 1x1 payload) followed by DA1, which is
     always answered and bounds the wait. DA1 also tells us clipboard write is
     allowed (trailing `52`).
  3. DECRQM for modes 1016, 2048, 2026, 2031. `;0` or a timeout means absent.
     This is the cleanest per-feature probe Ghostty offers.
  4. Pixel geometry from `CSI 14 t` (text area) and `CSI 16 t` (cell size).
     Never trust `ws_xpixel` from `TIOCGWINSZ`: it includes window padding and
     can be up to a cell too large.
  5. Version-gate on the XTVERSION string. Ghostty 1.3.1 keeps placements when
     an image id is retransmitted; 1.4.0 clears them, and adds animation and
     relative placements.
- `term::render` — `trait PageRenderer { fn draw(&mut self, frame, area) }` with
  `KittyRenderer` and `CellRenderer`. Chosen once from caps; switchable at
  runtime for debugging.
- `input` — keyboard and mouse into Servo events. Enter the alt screen first,
  then push Kitty keyboard flags 31: the flag stack is per screen and a fresh
  alt screen starts empty, and flag 8 is what makes release events work for
  Enter, Tab, Backspace and bare modifiers. That gives Servo real keydown and
  keyup. Linux GTK never sends repeat events, so synthesize auto-repeat from a
  press without a release. Mouse: modes 1003, 1006 and 1016 together. Mode 1016
  coordinates are 0-based, can be negative inside window padding and are not
  throttled, so clamp and coalesce. Wheel events are discrete only; do our own
  smooth scrolling. Resize comes from mode 2048 in-band reports, which also
  fire on font-size changes, so no SIGWINCH handling in tier 1. The user can
  turn off mouse reporting in Ghostty undetectably, so every feature must be
  keyboard reachable. Two-tier keybindings: send the key to Servo first, and only act on
  our own binding when `notify_input_event_handled` reports the page did not
  consume it. That is what stops `j` from scrolling while typing in an input.
- `ui` — ratatui layout: page area, URL bar, status line. Modes: normal,
  insert (page has focus), command (`:`/`o` prompt).
- `store` — diesel schema and migrations: `history`, `settings`. Bookmarks,
  tabs and sessions come later.
- `main` — CLI (`sergho [URL]`, `--screenshot out.png` headless mode,
  `--renderer kitty|cells`), logging to a file (never stdout), shutdown
  ordering.

Sizing rule: viewport pixels = page area cols x cell width by rows x cell
height, with cell size from `CSI 16 t` and the text area from `CSI 14 t` or
the mode 2048 report, hidpi scale 1.0. Re-derive on every 2048 report,
including font-size changes that keep the same rows and cols.

Servo preference overrides at startup (defaults that bite): `hard_fail = false`
(a content-process panic must not kill the TUI), `layout_grid_enabled = true`,
`dom_webxr_enabled = false`, `dom_gamepad_enabled = false`,
`dom_sharedworker_enabled = false`, WebGL/WebGPU off. Use
`Preferences::default()` not `const_default()`, so the UA string and
`$http_proxy` are picked up. Install the rustls `aws_lc_rs` crypto provider
before building Servo. Do not call `servo.setup_logging()`; install our own
logger.

Shutdown ordering: leave raw mode and restore the screen first, then drop the
host. `Drop for ServoInner` blocks while it pumps the shutdown.

Frame path details that are not obvious:

- `notify_new_frame_ready` -> `webview.paint()` -> `rendering_context.read_to_image(rect)`.
  Result is RGBA8, tightly packed, top-down. `present()` is not needed.
- Send only the wheel event for scrolling. Servo synthesizes the scroll itself
  unless the page calls `preventDefault()`. Sending wheel plus scroll double
  scrolls. Sign: negative y scrolls down.
- `SoftwareRenderingContext::new` sets `LIBGL_ALWAYS_SOFTWARE=1` in the process
  environment, so create it first thing in `main`, before any threads.

## 3. Milestone 1: example.com inside Ghostty

Definition of done:

1. `sergho https://example.com` inside a bare Ghostty window shows the page as
   pixels in the page area, with URL bar and status line.
2. `j`/`k`/arrows/space/PageUp/PageDown scroll; `gg`/`G` jump; `o` or `:`
   opens the URL prompt; Enter loads; `r` reloads; `H` goes back; `q` quits
   and the terminal is restored cleanly, including on Ctrl-C and on a Servo
   crash.
3. Terminal resize resizes the viewport and repaints.
4. The same binary inside tmux falls back to the cell renderer and still works.
5. `sergho --screenshot out.png URL` writes a PNG with no terminal involved.
   This is the first thing to build: it proves linking and headless rendering
   before any TUI code exists.

Build order:

1. `Cargo.toml`: trimmed Servo features and the milestone 1 dependency set
   (section 7). Verification build.
2. `servo_host.rs` from the research sketch, plus `--screenshot`. Check the
   binary size and link time, and run once with
   `env -u DISPLAY -u WAYLAND_DISPLAY` to confirm surfaceless EGL works.
3. `term::caps` probe and cell size.
4. `KittyRenderer`, shared memory and Unicode placeholders from day one. At
   startup: transmit the first frame, create one virtual placement
   `a=p,i=1,U=1,c=COLS,r=ROWS,q=2`, and fill the page area with placeholder
   cells: U+10EEEE plus the row diacritic (and column diacritic for the first
   30 columns, inferred beyond that), foreground colour set to the image id.
   Those cells live in the ratatui buffer like any other cell. Per frame:
   write the RGBA into a fresh `/dev/shm/sergho-fN` object (rotate four
   names, Ghostty unlinks each as it reads it), then send
   `a=t,i=1,f=32,s=W,v=H,t=s,q=2` with the base64 name. Pace submissions to
   30 per second by default (a `--fps` knob, 60 is fine on this hardware);
   only the newest Servo frame is kept when frames arrive faster than the
   pace. Probe round 2 showed a burst of retransmits
   against a normal placement freezes the image and a subsequent re-place
   makes it vanish, while 10 fps steady state was fine. On resize, delete and
   recreate the image and placement. `q=2` matters: Ghostty's outbound
   mailbox blocks when full, so a client that does not read acks can
   deadlock the terminal. Cleanup with `a=d,d=A` on exit and in a panic
   hook, together with popping keyboard flags and leaving the alt screen.
   Never use `d=r` or `d=R`: on 1.3.1 they delete everything. Never re-issue
   a normal placement with the same `p=` on 1.3.1 (tracked-pin leak), and
   never rely on transmit-only updates of a normal placement. For a terminal
   without placeholder support, the fallback pattern is transmit plus place
   with an explicit `p=` every frame, which also survived the burst. Wire
   fallback for later tiers is `t=d` with `o=z` level 1 in 4096-byte chunks,
   tiled by dirty rectangle; `o=z` with `t=s` is broken on 1.3.1. Animation
   frames are unusable on 1.3.1 and arrive in 1.4.0.
   The two ten-minute checks from section 9 are done (both rounds in
   `docs/research/kitty-probe-results.md`). `tools/kitty-probe` re-runs them
   from a bare Ghostty window, useful after a Ghostty upgrade:

   ```
   cargo run --release --manifest-path tools/kitty-probe/Cargo.toml
   ```
5. `CellRenderer`: half-block first (2 samples per cell), quadrant refinement
   after.
6. `input`, `ui`, main loop, shutdown.
7. Test ladder: example.com, then news.ycombinator.com, then heavier sites.

### Milestone 1 status

| Step | State |
|---|---|
| 1. Cargo features and dependency set | done |
| 2. Servo host and `--screenshot` | done |
| 3. Capability probe and cell size | done |
| 4. Kitty renderer (shm, U=1, pacing) | done, bare loop without ratatui |
| 5. Cell fallback renderer | next |
| 6. Input, ratatui chrome, URL prompt, main loop | done (`docs/research/step4-results.md`); plus early link hints (`f`) |
| 7. Test ladder | example.com and Hacker News pass in graphics mode |

## 4. Milestone 2: single-site niceties

- Link hints (vimium style): `evaluate_javascript` collects anchors with
  `getBoundingClientRect()`, overlay labels in the chrome, synthesize clicks.
- Find in page, zoom in/out, forward/back, history recording, URL bar
  completion from history.
- Ghostty extras from section 8: OSC 22 pointer shapes fed straight from
  Servo's `notify_cursor_changed` (Ghostty accepts W3C CSS cursor names, so
  the mapping is nearly one to one), OSC 9;4 page-load progress in the Ghostty
  tab, OSC 8 hyperlinks in the status bar, OSC 52 clipboard write for yank
  (read is user-gated by a GUI prompt and may never answer, so always time
  out), mode 2031 light/dark reporting mapped to `notify_theme_change`, OSC
  10/11 colour queries to match the page background to the theme, OSC 66 text
  sizing for multi-cell headings in the cell renderer, focus events (1004) to
  pause rendering when unfocused.
- Performance: dirty-rect uploads, frame pacing off `webview.animating()`,
  worker-thread encoding, optional downscale.

### Visual mode (vim `V` for web pages)

Investigated 2026-09-03; feasible on Servo's real Selection API, no overlays.

- Servo implements `Selection` (`selectAllChildren`, `setBaseAndExtent`,
  `extend`, `collapse`, `toString`, `containsNode`; servo-script
  `dom/selection.rs`) and layout paints document selections through
  `build_display_list_for_text_selection` with `::selection` styling
  (servo-layout `display_list/mod.rs`, stylo `selector_parser.rs`). So a
  selection made from JavaScript shows up highlighted in our frame for free.
- Unit of selection is a block: the leaf-most visible block-level text
  container (`p`, `li`, `h1` to `h6`, `pre`, `blockquote`, `td`, `th`, `dt`,
  `dd`, `figcaption`, `summary`, and `div`/`section`/`article` with direct
  text). A page-side helper enumerates them in document order with their
  rects and keeps anchor and cursor indices.
- Keys: `V` enters visual mode on the first visible block (or the block
  under the mouse); `j`/`k` move the cursor block and extend the selection
  from the anchor in either direction; `o` swaps anchor and cursor; `gg`/`G`
  jump; `y` yanks `getSelection().toString()` to the system clipboard via
  OSC 52 and exits; `Esc` exits and clears. The cursor block is kept in view
  with `scrollIntoView({block: "nearest"})`. Navigation exits the mode.
- Later: character-wise `v`, word motions, `Enter` to follow the first link
  in the selection, `::selection` colour matched to the terminal theme.

## 5. Milestone 3: tabs

Multiple `WebView`s on one `Servo`, a tab bar, and sessions persisted in
SQLite. `request_create_new` decides whether target=_blank opens a tab.

## 6. Later ideas

- Reader/text mode over SSH and tmux via JavaScript extraction rendered as
  ratatui paragraphs.
- libghostty-vt in tests to assert the screen state our escapes produce.
- Servo multiprocess and sandbox (`run_content_process`) once the single
  process path is solid.

## 7. Dependencies for milestone 1

```toml
[dependencies]
servo = { version = "=0.5.0", default-features = false, features = [
    "baked-in-resources", "bundled_freetype", "js_jit",
] }
dpi = "0.1"          # PhysicalSize
euclid = "0.22"      # Scale, Point2D
url = "2.5"
rustls = { version = "0.23", default-features = false, features = ["std", "tls12", "logging", "aws-lc-rs"] }
image = { version = "0.25", default-features = false, features = ["png"] }

ratatui = "0.30"
crossterm = "0.29"
base64 = "0.22"      # Kitty graphics payloads
flate2 = "1"         # optional o=z compression experiments

diesel = { version = "2.3", features = ["sqlite"] }
diesel_migrations = "2.3"

anyhow = "1"
log = "0.4"
env_logger = "0.11"  # to a file; stdout belongs to the TUI
clap = { version = "4", features = ["derive"] }
```

Exact versions of `dpi`, `euclid`, `url`, `image` and `rustls` should be
checked against `Cargo.lock` so they unify with Servo's picks.

## 8. Ghostty feature inventory

Verified against the installed Ghostty 1.3.1 by probing the live terminal,
driving Ghostty's own parsers through FFI as an oracle, and reading the
ghostty source. Full tables with evidence are in `research/ghostty-terminal.md`
sections 6a to 6e. "Terminfo" says whether the capability is discoverable from
the `xterm-ghostty` entry; everything else needs a runtime probe.

Graphics:

| Capability | 1.3.1 | Terminfo | Sergho use |
|---|---|---|---|
| Kitty graphics, `t=s` shared memory | yes, Linux included | probe | primary transport, 156 fps at 1080p |
| `t=d` direct base64, chunked, `o=z` zlib | yes; `o=z` broken with `t=s` | probe | wire fallback, 15 fps zlib, 4 fps raw |
| `t=f` / `t=t` files | yes; `t=f` never deleted by Ghostty | probe | second-tier fallback via `/dev/shm`, we unlink |
| `f=32` RGBA, `f=24` RGB, `f=100` PNG | yes | probe | `f=32` only, matches Servo, no swizzle |
| Placements, z-index, crop | yes | probe | one placement, `z<0` under chrome |
| Unicode placeholders `U=1` | yes | probe | **primary placement**; ~8 to 12 percent slower than a normal placement, survives retransmit bursts |
| Animation `a=f`/`a=a` | **no**, 1.4.0 | probe | tile dirty rects instead |
| Relative placements | **no**, 1.4.0 | probe | unavailable |
| `a=q` query, `q=` quiet levels | yes | probe | probe once, then `q=2` per frame |
| `image-storage-limit` | 320 MB per screen | config | irrelevant with one image id |
| Sixel, iTerm2 OSC 1337 | **no**, deliberate | absent | never build |

Input:

| Capability | 1.3.1 | Terminfo | Sergho use |
|---|---|---|---|
| Kitty keyboard, all five flags | yes | `fullkbd` | flags 31 after entering alt screen |
| Key release events | yes, needs flags 2 and 8 | via `fullkbd` | real keyup for Servo |
| Repeat events | **no** on Linux GTK | | synthesize auto-repeat |
| Bare modifiers | yes with flag 8 | | shift-drag, ctrl-click |
| SGR mouse 1006, motion 1003 | yes | `XM`/`xm` | hover for CSS `:hover` |
| Pixel mouse 1016 | yes, 0-based, may be negative | probe | pixel-exact clicks |
| Focus events 1004 | yes, reports state on enable | `fe`/`fd` | pause when unfocused |
| Wheel | discrete only | | own smooth scrolling |
| `mouse-reporting=false` toggle | yes, undetectable | config | everything keyboard reachable |
| Bracketed paste 2004 | yes | `BE`/`BD` | paste into forms |

Geometry, sync, colour:

| Capability | 1.3.1 | Terminfo | Sergho use |
|---|---|---|---|
| `CSI 14 t` text area px, `CSI 16 t` cell px, `CSI 18 t` cells | yes | probe | authoritative viewport size |
| `TIOCGWINSZ` pixels | yes, includes padding | | change detection only |
| Mode 2048 in-band resize | yes, reports on enable and on font change | probe | replaces SIGWINCH |
| Mode 2026 synchronized output | yes, **1 s watchdog**, cleared on resize | `Sync` | wrap cell repaints, never hold across blocking work |
| Mode 2027 grapheme clustering | yes, on by default | probe | correct widths in chrome |
| Mode 2031 colour-scheme reporting | yes, `DSR ?996 n` | probe | `prefers-color-scheme` |
| OSC 10/11/12, OSC 4/104, OSC 21 | yes | partly (`ccc`, `initc`) | theme matching, palette |
| Truecolour | yes | `Tc`, `RGB` | cell renderer |
| Styled and coloured underlines | yes | `Su`, `Smulx`, `Setulc` | link styling in chrome |

Integration:

| Capability | 1.3.1 | Terminfo | Sergho use |
|---|---|---|---|
| OSC 8 hyperlinks | yes | probe | clickable URLs in chrome |
| OSC 52 clipboard write / read | yes / yes but `ask` prompt | `Ms` | yank; paste with timeout |
| OSC 22 pointer shape, CSS names | yes | probe | mirror Servo's cursor |
| OSC 9 and OSC 777 notifications | yes, 1 per second | probe | Notification API |
| OSC 9;4 progress | yes, since 1.3.0 | probe | page-load progress in tab |
| OSC 99 kitty notifications | **no** | | use OSC 9 / 777 |
| OSC 66 text sizing | yes | probe | large headings in cell mode |
| OSC 7 cwd, OSC 133 prompts | yes | probe | marginal |
| XTVERSION | yes, `ghostty 1.3.1-arch2` | `XR`/`xr` | primary detection, works through tmux passthrough |
| DA1 / DA2 / DA3 | yes / yes, hardcoded no version / **no** | `RV`/`rv` | DA1 bounds probe waits; never version-sniff DA2 |
| DECRQM | yes | probe | cleanest per-feature probe |
| XTGETTCAP | yes, one DCS per cap, **silent on unknown** | | read `TN`/`RGB`, always time out |
| Block glyphs to octants from internal sprite font | yes | | font-independent 2x4 subcell renderer |

Ghostty keybind actions have no escape-sequence entry point, so sergho cannot
and should not drive them. Custom shaders, splits, tabs and themes are out of
scope.

## 9. Risks and unknowns

- **Step 2 done (2026-09-03, `docs/research/step2-results.md`).** Servo
  links and renders headlessly. Trimmed feature set builds with zero
  warnings; link step 5.3 s; 14 dynamic libraries (fontconfig, freetype,
  png, brotli, zlib, libstdc++). example.com to PNG in 0.79 s, Hacker News
  in 2.0 s. Headless with `DISPLAY` and `WAYLAND_DISPLAY` unset works, so
  surfaceless Mesa EGL is confirmed and the design holds over SSH. Clean
  exit on bad URLs, no shutdown hang. Debug binary is 1.2 GB because every
  dependency carries full DWARF; consider
  `[profile.dev.package."*"] debug = false` (or `debug = "line-tables-only"`)
  to cut size and link time once the team is not debugging inside Servo.
- **Steps 3 and 4 done (2026-09-03, `docs/research/step3-results.md`).**
  Live pages render inside Ghostty over shared memory with a U=1 placement:
  `src/term/caps.rs` (probe), `src/term/kitty.rs` (renderer, full 297-entry
  diacritics table), `src/term/mod.rs` (raw mode, alt screen, panic hook),
  `src/app.rs` (paced loop, vim-ish scrolling, 100 ms resize debounce,
  SIGINT/SIGTERM via an atomic flag). Probe on this machine: cell 10x20 px,
  142x43 cells, text area 1420x860, modes 1016/2048/2026/2031 all supported.
  tmux refusal, panic hook and `--screenshot` regression verified by the
  worker; Hacker News on screen, scrolling and window resize verified by eye.
  First run burned a full core idle: the poll timeout was derived from the
  last submit time unconditionally, so it hit zero 1/fps after any submit
  and the loop spun. Fixed by only shortening the wait while a frame is
  pending; idle CPU is now low and scrolling is smooth. Review notes:
  status line truncation was by byte index (fixed, now by char; width-aware
  truncation comes with ratatui); `KittyRenderer::submit` asserts on frame
  size instead of returning an error; non-Ghostty terminals with Kitty
  graphics (kitty itself) are refused for now and deserve a `--force` flag.
- **Step 6 done (2026-09-03, `docs/research/step4-results.md`).** ratatui
  chrome, Kitty keyboard flags with real press and release, mouse via mode
  1006 mapped to cell centres (crossterm 0.29 parses mode 1016 as unsigned
  and would break on Ghostty's negative padding coordinates), OSC 22 pointer
  shapes, URL prompt, focus and paste events, and Vimium-style link hints
  pulled forward from milestone 2. Servo finding: handled status is
  unreliable for printable keys because the synthesized `keypress` event's
  flags overwrite the `keydown` result (`servo-script-0.5.0/dom/document/
  document_event_handler.rs`), so input focus is tracked through
  `EmbedderControl::InputMethod` show/hide instead. Review fixes applied
  after: two-tier dispatch is now asynchronous (a bound key is parked with
  its event id until Servo's handled report arrives or 50 ms pass, then our
  binding runs unless the page consumed it); arrows, Home, End, PageUp,
  PageDown and Space no longer have sergho bindings because Servo scrolls
  them natively (`document_event_handler.rs:2183-2199`) and they were
  double-scrolling; `j`/`k` scroll three real terminal rows instead of
  servoshell's 76 px per row; `hide_embedder_control` only clears focus
  tracking for the input-method control it recorded.
- **Corrections to the research sketch** found by the worker: surfman's
  error type does not implement `std::error::Error` (map it explicitly),
  `Opts` must be passed through `ServoBuilder::opts`, and the `Code` mapping
  for characters had to be written. The scroll helper still uses
  servoshell's 76 px "line"; step 3 should pass real cell heights instead.
- **Throughput is solved on paper, not in Rust.** Shared memory measured 156
  fps at 1080p and 347 fps at 720p from Python; the Rust memcpy path should be
  faster. Servo's own paint time is unmeasured and is the dominant term.
- **Probe results (2026-09-03, `docs/research/kitty-probe-results.md`),
  Ghostty 1.3.1, 1400x600 RGBA, 3.36 MB per frame.** Transmit-only updates
  of a placed image work, confirmed by eye at 2 fps. Throughput: ~660 fps for
  a normal placement, ~610 fps for a Unicode placeholder, our side 1.4 to 1.7
  ms per frame. A 90-frame ack-paced burst against a normal placement left
  the image frozen; re-placing it once then made it vanish. The same burst
  with transmit plus place every frame stayed live, and the same burst
  against a U=1 placement stayed live. A steady 10 fps run of 120 frames on
  a normal placement was fine, so the failure is rate-driven, consistent
  with storage eviction racing the renderer. Decisions: U=1 placement, frame
  pacing at 30 per second by default, no transmit-only updates of normal
  placements.
- **Still open from the probe.** Whether pacing alone would have saved the
  normal placement (untested, and moot with U=1). Behaviour on Ghostty 1.4,
  where retransmit clears placements. Whether long sessions leak placeholder
  bookkeeping; the research agent saw no resident memory growth over 500
  frames for normal placements, U=1 was not leak-tested.
- **Shared memory tearing.** There is no lock between our memcpy and Ghostty's
  mmap. Four rotating names make a collision unlikely, not impossible. Watch
  for it under sustained scrolling; add ack-based flow control if seen.
- **1.3.1 versus 1.4.0.** Retransmitting an image id keeps placements on 1.3.1
  and clears them on 1.4.0. Version-gate on XTVERSION or use placeholders.
- **tmux.** Passthrough carries images and XTVERSION works through it, but
  key release and pixel mouse are lost, so tmux is tier 3 (cells) for v1.
  Whether Unicode placeholders survive tmux 3.7 redraws is unverified and is
  the one experiment that could promote tmux to tier 2.
- **Terminal state on crash.** A panic hook must pop keyboard flags
  (`CSI < u`), leave the alt screen, delete images (`a=d,d=A`) and disable
  mouse modes, or the user's shell is left in a strange state.
- **Feature trim unverified.** `default-features = false` with the three
  features has not been compiled here yet.
- **Fonts.** Servo needs fontconfig and real fonts on the host. Fine on a
  desktop, tofu in a bare container.
- **Servo 0.x API churn.** Pin exact, upgrade deliberately.

## 10. Open questions

1. Keybinding model: vim-like normal/insert modes as sketched, or plain
   browser keys with a modifier?
2. Should `--screenshot` headless mode stay as a supported feature? It is a
   great test harness either way. Recommendation: keep it permanently; it
   already works and is the fastest regression check we have.
2a. From the step 2 worker: debounce `resize()` during window drags?
   Recommendation: yes, about 100 ms, since mode 2048 reports fire
   continuously while dragging and each resize re-lays-out the page.
2b. From the step 2 worker: follow Ghostty's light/dark reporting into
   Servo? Recommendation: yes in milestone 2, via `notify_theme_change` and
   the shell background colour preference from an OSC 11 query.
3. Database location: XDG data dir (`~/.local/share/sergho/sergho.db`) by
   default?
4. Milestone 1 test target is example.com then Hacker News per the README.
   Any specific "harder site" you want as the third rung?
