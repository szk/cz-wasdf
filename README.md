# cz-wasdf

[wasdf](https://github.com/szk/wasdf) (the wasd/hjkl TUI file manager) running
directly on the M5 CardputerZero LCD (320x170, `/dev/fb_lcd`) — no terminal
emulator, no crossterm.

## How it is put together

wasdf is a git submodule (`wasdf/`) and is compiled **unmodified**. Only its
device boundary is swapped:

| upstream (`wasdf/crates/wasdf/src/app/`) | cz-wasdf replacement | |
|---|---|---|
| `terminal.rs` — crossterm terminal, Kitty keyboard flags, `convert_key` | `src/overlay/terminal.rs` | opens `FbBackend` with the PCF font; `KeyTranslator` turns evdev codes into wasdf's core `Key` (US layout) |
| `event_loop.rs` — crossterm input thread | `src/overlay/event_loop.rs` | same loop, input thread reads evdev (all keyboards, hot-plug rescan) |

### Images and video (kitty graphics)

Set `@/settings/Display/image-protocol` to `kitty`. The data path is built for
video:

- wasdf writes a preview's pixels once into POSIX shared memory and sends only
  a control string (`a=t,t=s,i=…` to transmit, then `a=p` / `a=d` to place,
  move and delete — no pixels again).
- A child in the pty panel draws the same way: the pty reader cuts its kitty
  APCs out of the stream before vt100, keeps the child's cursor, and forwards
  them offset to the panel with `q=2`. For video, only the newest `a=T,t=s`
  frame per position is kept. Run e.g.
  `mpv --vo=kitty --vo-kitty-use-shm=yes FILE` in the pty panel (it is told
  the panel size in pixels via TIOCGWINSZ).
- `src/kitty.rs` maps the shm/file in place as the image store and unlinks
  the name; `FbBackend::flush` converts from that mapping straight into the
  framebuffer. **One copy, shm → fb**, with no shadow or row buffer in
  between (text pixels come from the shadow, picture pixels from the
  mapping, per dirty span).

`sixel` is not drawn on the LCD: the image area reads `image-protocol: sixel
not available` above the symbol cells; `off` keeps the symbol cells.

`src/main.rs` pulls in every other wasdf module from the submodule with
`#[path]` and points those two at the overlay. The platform layer is the
`cz_wasdf` library:

- `src/fbbackend.rs` — ratatui 0.30 `Backend`: cells → RGB565 shadow buffer → dirty spans → framebuffer
- `src/pcf.rs` — PCF bitmap font reader (Fusion Pixel 10px)
- `src/input.rs` — evdev keyboard polling, software key repeat
- `src/kitty.rs` — kitty graphics interpreter (shm/file mapped in place)
- `src/sixel.rs` — sixel decode for image rectangles

`examples/fbdemo.rs` is the backend demo / benchmark (`cargo run --example fbdemo`).

### Updating wasdf

```sh
git -C wasdf pull            # or checkout a specific commit
git diff --no-index wasdf/crates/wasdf/src/app/event_loop.rs src/overlay/event_loop.rs
```

Port any upstream change to the event loop into the overlay, and mirror
dependency changes from `wasdf/crates/wasdf/Cargo.toml` into `Cargo.toml`
(minus `crossterm`).

## Build

1. `git submodule update --init`
2. `assets/fonts/font.pcf` is committed (Fusion Pixel 10px monospaced, its locale
   builds merged by `assets/fonts/mergebdf.py`).
3. `./build.sh --setup` (once: rustup target, cargo-zigbuild, cargo-deb; zig via `brew install zig`)
4. `./build.sh` — validates `app-builder.json`, runs
   `cargo zigbuild --target aarch64-unknown-linux-gnu.2.36`, writes the license
   notices, `cargo deb`, validates the package, copies it to `build/`, then
   installs it on a device over adb (`--no-deploy` to skip). No Docker.

Plain type-check: `cargo check --target aarch64-unknown-linux-gnu --all-targets`.

## Publish (cardputer.cc store)

`./deploy.sh` builds, validates, and runs `czdev publish --deb build/…deb`,
which opens a pull request against the store's packages repo (install
[czdev](https://github.com/m5stack/CardputerZero-AppBuilder) and
`czdev login` once). `./deploy.sh --check` stops before publishing;
`./deploy.sh --meta` updates only the listing. A first release is not
auto-merged: post a video of the app on a real device in the PR.

- `app-builder.json` is the store contract; `packaging/validate.py` checks it
  against `Cargo.toml`, the store rules (categories, 320x170 screenshots, a
  square 128–512 px icon, no template placeholders) and the built `.deb`
  (control fields, APPLaunch layout, `.desktop` → binary and icon).
- Bump `version` in `Cargo.toml` and `app-builder.json` together; the store
  only accepts a newer version.
- Screenshots are the real LCD output, rendered headless on any machine:

  ```sh
  cz-wasdf --screenshot screenshot/x.png --keys "@ s s s s Enter Enter" DIR
  ```

  (`--keys` takes wasdf key names, space-separated; `CZ_FONT=assets/fonts/font.pcf`
  and a scratch `WASDF_CONFIG_DIR` off the device.)

## License

Apache-2.0 (`LICENSE`, `NOTICE`). The package installs
`/usr/share/doc/cz-wasdf/{copyright,NOTICE,THIRD-PARTY-LICENSES.txt}`; the last
is generated at build time by `packaging/third_party.py` from the crates
actually linked, and the build fails on a license not yet reviewed there.
Notable terms: `chafa-syms-rs` (via wasdf) is LGPL-3.0-only and statically
linked — the LGPL/GPL texts ship with the package and this repository is the
source offer for relinking; three steel-core dependencies are MPL-2.0
(unmodified); the bundled font is SIL OFL 1.1 (merged locale builds, no
Reserved Font Name). Template-derived parts keep their MIT notice
(`packaging/licenses/CardputerZero-Template-MIT.txt`).

## Run (on device)

```
cz-wasdf [DIR] [--font F.pcf] [--fb DEV] [--grab] [--check] [--screenshot OUT.png [--keys KEYS]]
```

- env: `CZ_FONT` (`/usr/share/APPLaunch/share/font/cz-wasdf.pcf`), `CZ_FB` (`/dev/fb_lcd`), `CZ_GRAB=1` (exclusive keyboard),
  `CZ_REPEAT=DELAY,PERIOD` (key repeat in ms, default `400,50`; `0` = off)
- **Key repeat:** the built-in keyboard's device tree enables no kernel
  autorepeat, so held keys repeat in software (`src/input.rs`); a keyboard the
  kernel repeats for (USB) keeps the kernel's own rate. Repeats reach wasdf as
  presses, as from a legacy terminal, so a held `s` keeps moving.
- starts in `DIR`, else `$HOME`
- **Sym layer:** while Sym is held the built-in keyboard (recognised by its
  KEY_CD / KEY_DVD layer keys, per the v5 device tree overlay) sends
  placeholder keypad/JIS codes; `KeyTranslator` decodes them to the blue
  legends (`Sym+1` = `!` … `Sym+M` = `?`). `/usr/share/keymaps/tca8418_keypad_m5stack_keymap.map`
  overrides entries when present. External keyboards are not decoded.
- **Glyph widths:** a glyph takes the cells its Unicode width says — what
  ratatui laid out. East Asian *ambiguous* characters (●, ■, ▶, box drawing)
  are one cell, squashed into it even though the CJK font draws them 10px
  wide; nothing spills into a neighbour. Two-cell glyphs follow the terminal
  rule that overwriting either half erases all of it. Together: scrolled text
  leaves no residue.
- `--check` prints font coverage
- The suspended editor (`E`) needs a tty: it works when launched over ssh/serial,
  otherwise it is refused with a notice — use the pty panel instead.
