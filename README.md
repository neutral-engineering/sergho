# sergho - servo for ghostty (and wezterm... and kitty... etc.)

servo browser as ghostty terminal web browser

sergho is a web browser that runs inside your terminal. [servo](https://servo.org)
fetches, lays out and paints the page off screen, and sergho draws each frame
into [ghostty](https://ghostty.org) with the kitty graphics protocol. the url
bar and status line are ordinary terminal cells drawn with
[ratatui](https://ratatui.rs). you get real pages (css, javascript, images),
not a text rendering of them.

```sh
curl -fsSL https://raw.githubusercontent.com/neutral-engineering/sergho/main/install.sh | sh
sergho
```

linux and macos, and it wants a ghostty window: see [requirements](#requirements)
and [install](#install).



https://github.com/user-attachments/assets/372e5b3b-33e7-4cdf-ae5e-fbc29d7d90a6



# goal

a simple browser in the terminal for ghostty/etc. to browse the web

ideally:
- safe
- good
- performant
- single binary
- sqlite via diesel as history/settings/etc.

# status

early and experimental. it loads a page, scrolls, follows links, fills in
forms and goes back and forward. today it only runs in ghostty; wezterm,
kitty and tmux are goals, not features. there are no tabs, no saved history
and no bookmarks yet (see [not there yet](#not-there-yet)).

servo runs inside the sergho process with no sandbox, and servo itself is
still a young engine. don't use sergho for banking or anything else you
would mind a hostile page getting at.

# requirements

- Linux, x86_64 or aarch64, or macOS. Tested on macOS 15 on Apple silicon.
- Ghostty, in a plain window. Tested with Ghostty 1.4.0. WezTerm is
  experimental. sergho refuses other terminals unless you pass
  `--graphics direct` or `--graphics kitty`, and always refuses tmux; a
  renderer for those is planned.
- sergho and Ghostty on the same machine. Frames are handed over through
  shared memory, so it does not work over SSH.
- On Linux, Mesa's EGL libraries. Servo paints in software (llvmpipe); no GPU
  needed. macOS needs nothing extra.
- On Linux, fontconfig and some fonts.

| Distro | Runtime packages |
|---|---|
| Arch | `mesa fontconfig` and a font such as `ttf-dejavu` |
| Debian / Ubuntu | `libegl1 libgl1-mesa-dri libfontconfig1` and a font such as `fonts-dejavu-core` |

# install

Prebuilt binaries for Linux are attached to each
[release](https://github.com/neutral-engineering/sergho/releases):

```sh
curl -fsSL https://raw.githubusercontent.com/neutral-engineering/sergho/main/install.sh | sh
```

The script installs the latest published release in `~/.local/bin` by default.
On Linux it downloads a prebuilt binary and checks its SHA-256.
Set `SERGHO_INSTALL_DIR` to install somewhere else, or
`SERGHO_VERSION=v0.0.2` to pick a specific release.
`SERGHO_VERSION=tip` installs the newest build of `main`, which is rebuilt on
every push and may be broken.

No macOS binaries are published. On macOS the script resolves the latest
release tag and builds it with `cargo install`, so it needs the
[build tools](#build-from-source) and takes several minutes. A specified
`SERGHO_VERSION` tag is built instead. macOS requires v0.0.2 or newer;
the installer reports an error if the selected release is v0.0.1.

| Asset | Built on | Notes |
|---|---|---|
| `sergho-x86_64-unknown-linux-gnu` | Ubuntu 24.04 | needs glibc 2.39 or newer |
| `sergho-aarch64-unknown-linux-gnu` | Ubuntu 24.04 | needs glibc 2.39 or newer |
| `sergho-x86_64-archlinux` | Arch Linux | what the installer picks on Arch |

The binary is about 130 MB: it contains all of Servo and SpiderMonkey.

# build from source

You need a recent stable Rust (1.89 or newer) and a few system packages:

| Platform | Build packages |
|---|---|
| Arch | `base-devel cmake python clang curl fontconfig` |
| Debian / Ubuntu | `build-essential cmake pkg-config python3 libclang-dev curl libfontconfig1-dev` |
| macOS | Xcode or its Command Line Tools, and `cmake` (e.g. from Homebrew) |

```sh
git clone https://github.com/neutral-engineering/sergho
cd sergho
cargo build --release --locked
./target/release/sergho
```

Or, from the clone, straight into `~/.cargo/bin`:

```sh
cargo install --locked --path .
```

Keep `--locked`. Servo 0.5 depends on pre-release crypto crates, and a fresh
dependency resolve can pick versions that no longer compile together.

The first build compiles about 880 crates and takes roughly 5 minutes on a
16-core machine. The build downloads a prebuilt SpiderMonkey from the
[servo/mozjs](https://github.com/servo/mozjs/releases) releases with `curl`.
If that download fails it quietly falls back to building SpiderMonkey from
source, which takes 20 to 60 minutes. Python and libclang are only needed at
build time, by Servo's build scripts.

Use `--release`. A debug build works but the binary is over 1 GB.

# usage

```sh
sergho                      # opens https://neutral.engineering
sergho example.com          # https:// is added when there is no scheme
sergho /path/to/page.html   # local file
```

| Option | Default | What it does |
|---|---|---|
| `--graphics auto\|kitty\|direct` | `auto` | How the page image is drawn. `auto` uses Kitty Unicode placeholders in Ghostty and a plain image placement in WezTerm (experimental). `kitty` and `direct` force one or the other and skip the terminal check, so you can try any terminal. |
| `--fps N` | `30` | Most frames drawn per second. |
| `--log FILE` | off | Append log output to a file. Set `RUST_LOG` for the level. |
| `--screenshot FILE.png` | off | Render the page to a PNG and exit. Needs no terminal. |
| `--width`, `--height` | `1280`, `800` | Viewport size for `--screenshot`. |
| `--timeout-secs N` | `30` | How long `--screenshot` waits for the page. |

## keys

Keys go to the page first. If the page doesn't use the key, sergho's binding
runs, so a site with its own `j`/`k` shortcuts keeps them.

| Key | Action |
|---|---|
| `o` / `O` | open a URL / edit the current URL |
| `f` | show link hints; type the letters to click one |
| `i` | focus the first text field on the page |
| `Esc` | leave a text field |
| `H` / `L` | back / forward |
| `r` | reload |
| `V` | select text (see [selecting text](#selecting-text)) |
| `y` | copy the page's selected text, or its address if nothing is selected |
| `j` / `k` | scroll down / up |
| `gg` / `G` | top / bottom of the page |
| `+` / `-` | zoom in / out |
| `q` | quit |
| `Ctrl+C` | quit, even while typing in a text field |

Arrow keys, Space, Page Up/Down, Home and End scroll the way they do in any
browser. The mouse works for clicking, hovering and wheel scrolling, and a
click on the URL bar edits the URL. While a text field has focus the status
line shows `INSERT` and every key goes to the page. Pasting goes to the focused
field, or to the URL prompt while that is open.

The URL prompt takes the usual editing keys: `Ctrl+A` / `Ctrl+E` to jump to the
start / end, `Ctrl+W` to delete a word, `Ctrl+U` / `Ctrl+K` to delete to the
start / end. Links that ask for a new tab open in the current page.

A drop-down opens as a menu in the terminal: `j` / `k` or the arrows move,
another letter jumps to the next option that starts with it, `Enter` or a click
chooses, `Esc` cancels. Where several options can be chosen, `Space` toggles
one and `Enter` is done.

## selecting text

`V` starts visual mode at the block of text under the mouse, or the first one
in view. A block is a paragraph, a list item, a table cell and the like.

| Key | Action |
|---|---|
| `j` / `k` | extend or shrink the selection by a block |
| `J` / `K` | the same by five blocks |
| `gg` / `G` | extend to the first / last block of the page |
| `o` | move the other end instead |
| `y` | copy the text and leave |
| `Esc`, `V` or `Ctrl+C` | leave without copying |

## clipboard

`y`, `Ctrl+X` in a text field and a page's own "copy" buttons write to the
system clipboard through the terminal (OSC 52, which Ghostty allows by
default). Pages can only do so within five seconds of a key press or click, the
status line shows what was copied, and password fields are never copied from.
Pages can read the clipboard only when you paste.

## screenshots

```sh
sergho --screenshot page.png --width 1280 --height 800 https://example.com
```

This is the same engine with no terminal attached, which also makes it a
quick way to check that Servo and Mesa work on your machine.

# not there yet

- tabs
- saved history, bookmarks and settings (the sqlite part of the goal)
- a cell-based renderer for tmux and for terminals without kitty graphics
- other terminals: wezterm uses an experimental direct-placement path, and `--graphics direct` or `kitty` will try any terminal; all of them need kitty graphics with shared-memory transfer
- selecting page text with the mouse, or less than a block of it
- find in page, downloads, a reader mode

# process

- research libraries/etc.
- pair down set of libraries/features to first goal (load a single page in ghostty)
- then build: other niceties for single-site view
- then: add tabs?
- profit?

# how it works

`docs/PLAN.md` is the design plan. `docs/research/` holds the notes it was
built from: how to embed Servo headlessly, what Ghostty's graphics, keyboard
and mouse protocols do in practice, and measurements. `docs/tasks/` holds
the work orders for each step. Much of this was written by AI agents during
development and it is kept as a record: where the notes and the code
disagree, the code is right.

`tools/kitty-probe` is a small standalone program that checks how a Ghostty
build handles Kitty graphics updates. Run it from a Ghostty window after a
Ghostty upgrade:

```sh
cargo run --release --manifest-path tools/kitty-probe/Cargo.toml
```

# testing

- yes

`cargo test` runs the unit tests and starts a real servo, so it needs the
runtime packages above.

ci runs fmt, clippy and the tests on a pull request once it is marked ready
for review, and again on every push to `main`. a maintainer can add the
`build` label to a pull request to get downloadable binaries for it.

# releasing

every push to `main` builds the binaries (ubuntu x86_64, ubuntu aarch64, arch)
and publishes them to the rolling `tip` prerelease. to cut a versioned
release, bump `version` in `Cargo.toml` and merge: the first push to `main`
with a version that has no release yet publishes `v<version>`.

# note:

i used [uzbl](https://www.uzbl.org) way back and it was neat for a time...

this is informed by the joy of that simple and focused browser alongside vimium/vimfx in chrome/firefox

# license

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option. Servo and the other dependencies carry
their own licenses; Servo is MPL-2.0. Release tarballs include a
`THIRD-PARTY-LICENSES.txt` with the license text of every crate in the
binary, generated by [cargo-about](https://github.com/EmbarkStudios/cargo-about)
from `about.toml`.

Unless you say otherwise, any contribution you submit for inclusion in
sergho is dual licensed as above, with no additional terms.
