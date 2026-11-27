//! cz-wasdf replacement for wasdf's `app/terminal.rs`.
//!
//! Upstream owns a crossterm terminal (alternate screen, raw mode, Kitty
//! keyboard flags) and converts crossterm key events into the core Key type.
//! Here the "terminal" is the CardputerZero LCD framebuffer driven by
//! [`FbBackend`], and keys come from evdev, translated by [`KeyTranslator`]
//! into the same core Key that upstream's `convert_key` produces.

use std::io;
use std::sync::OnceLock;

use cz_wasdf::fbbackend::FbBackend;
use cz_wasdf::pcf::Font;
use ratatui::Terminal;
use ratatui::backend::Backend;

use crate::core::{Key, KeyCode, KeyKind, Mods};
use crate::services::messages;

pub const DEFAULT_FONT: &str = "/usr/share/APPLaunch/share/font/cz-wasdf.pcf";
pub const DEFAULT_FB: &str = "/dev/fb_lcd";

/// The terminal type the event loop holds (upstream: `ratatui::DefaultTerminal`).
pub type Term = Terminal<FbBackend>;

/// Device paths and input policy, fixed once by `main` before [`init`].
#[derive(Debug, Clone)]
pub struct Config {
    pub font: String,
    pub fb: String,
    /// Take the keyboards exclusively so keys do not also reach the launcher.
    pub grab: bool,
    /// Software key repeat for keyboards the kernel does not repeat for (the
    /// built-in one). `CZ_REPEAT=DELAY,PERIOD` ms, `0` = off.
    pub repeat: Option<cz_wasdf::input::RepeatRate>,
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            font: std::env::var("CZ_FONT").unwrap_or_else(|_| DEFAULT_FONT.into()),
            fb: std::env::var("CZ_FB").unwrap_or_else(|_| DEFAULT_FB.into()),
            grab: std::env::var("CZ_GRAB").is_ok_and(|v| v != "0"),
            repeat: match std::env::var("CZ_REPEAT") {
                Ok(v) => cz_wasdf::input::RepeatRate::parse(&v),
                Err(_) => Some(cz_wasdf::input::RepeatRate::default()),
            },
        }
    }
}

static CONFIG: OnceLock<Config> = OnceLock::new();

pub fn configure(cfg: Config) {
    let _ = CONFIG.set(cfg);
}

pub fn config() -> &'static Config {
    CONFIG.get_or_init(Config::from_env)
}

/// Open the framebuffer with the PCF font and wrap it in a ratatui Terminal.
pub fn init() -> io::Result<Term> {
    let cfg = config();
    let font = Font::load(&cfg.font).map_err(|e| io::Error::other(format!("font {}: {e}", cfg.font)))?;
    let backend = FbBackend::open(&cfg.fb, font)?;
    Terminal::new(backend)
}

/// The same terminal on an in-memory frame of the LCD's size (screenshots).
pub fn init_memory(w: usize, h: usize) -> io::Result<Term> {
    let cfg = config();
    let font = Font::load(&cfg.font).map_err(|e| io::Error::other(format!("font {}: {e}", cfg.font)))?;
    Terminal::new(FbBackend::memory(w, h, font)?)
}

/// Blank the panel on the way out so the launcher does not inherit a stale frame.
pub fn restore(term: &mut Term) {
    term.backend_mut().kitty_clear();
    let _ = term.clear();
    let _ = Backend::flush(term.backend_mut());
}

/// Suspended form (the user's editor). There is no tty behind the LCD, so a
/// child is only run when wasdf itself was started from one (ssh / serial);
/// otherwise it is refused with a notice — disable, notify, continue. The pty
/// panel is the on-device way to run interactive programs.
pub fn run_suspended(term: &mut Term, argv: &[String], cwd: &std::path::Path) -> io::Result<()> {
    if argv.is_empty() {
        return Ok(());
    }
    // SAFETY: isatty on fd 0 has no preconditions.
    if unsafe { libc::isatty(0) } != 1 {
        messages::global().push(format!("{}: needs a tty; not available on the LCD (use the pty panel)", argv[0]), false);
        return Ok(());
    }
    let status = std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd).status();
    // The child may have scribbled on a console mapped to the same panel.
    term.clear()?;
    Backend::flush(term.backend_mut())?;
    status.map(|_| ())
}

/// The font's cell size in pixels — exact on the framebuffer.
pub fn cell_px(term: &mut Term) -> Option<(u16, u16)> {
    let (w, h) = term.backend().cell_px();
    Some((w as u16, h as u16))
}

/// What the framebuffer draws: kitty (the backend's interpreter), not sixel.
/// With sixel chosen the image area says "not available" (ui/graphics.rs).
pub fn graphics_support() -> crate::ui::graphics::Support {
    crate::ui::graphics::Support { kitty: true, sixel: false }
}

/// Execute graphics control strings (ui/graphics.rs) on the framebuffer —
/// the same bytes upstream writes to its tty. Kitty commands go to the
/// backend's kitty interpreter, which maps shm/file data in place; the flush
/// below is the one copy into the framebuffer.
pub fn write_graphics(term: &mut Term, cmds: &[crate::ui::graphics::Cmd]) -> io::Result<()> {
    if cmds.is_empty() {
        return Ok(());
    }
    let be = term.backend_mut();
    for c in cmds {
        let (x, y) = c.at.unwrap_or((0, 0));
        if let Some(body) = c.data.strip_prefix("\x1b_").and_then(|d| d.strip_suffix("\x1b\\")) {
            be.kitty(x, y, body.as_bytes());
        }
    }
    Backend::flush(be)
}

/// Stateful evdev → core Key translation for a US layout. Mirrors upstream's
/// `convert_key` semantics: shift is folded into characters and kept only for
/// non-character keys, modifier keys themselves produce no Key, and repeats /
/// releases are reported as such (the keymap ignores non-presses; a pty child
/// may want them).
#[derive(Debug, Default)]
pub struct KeyTranslator {
    /// Sym-layer decode for the built-in keyboard (see [`sym_table`]); filled
    /// on first use.
    sym: Option<std::collections::HashMap<u16, char>>,
    lshift: bool,
    rshift: bool,
    lctrl: bool,
    rctrl: bool,
    lalt: bool,
    ralt: bool,
    lmeta: bool,
    rmeta: bool,
    caps: bool,
}

/// The CardputerZero Sym layer, by the code each key sends while Sym is held
/// (`linux,keymap1` in the device tree overlay) → its blue legend. The codes
/// are placeholders — keypad and JIS key codes that happened to be free — so
/// they mean these characters only from the built-in keyboard. Shift does not
/// change them. Same table as the launcher's `cp0_keyboard_keymap.c`.
const SYM_LEGENDS: [(u16, char); 32] = [
    // number row: 1..0
    (26, '!'), (27, '@'), (39, '#'), (40, '$'), (41, '%'), (43, '^'), (51, '&'), (52, '*'), (53, '('), (94, ')'),
    // Q..P
    (55, '~'), (69, '`'), (70, '_'), (71, '-'), (72, '+'), (73, '='), (74, '['), (75, ']'), (76, '{'), (77, '}'),
    // A S D, G..L (F is the up arrow and stays silent)
    (79, ';'), (80, ':'), (81, '\''), (82, '"'), (83, '<'), (85, '>'), (86, '\\'), (89, '|'),
    // V..M (Z X C are the arrows)
    (90, ','), (91, '.'), (92, '/'), (93, '?'),
];

/// The system keymap the launcher installs; where present it overrides
/// [`SYM_LEGENDS`] entry by entry (`keycode 70 = underscore`).
const SYM_KEYMAP_FILE: &str = "/usr/share/keymaps/tca8418_keypad_m5stack_keymap.map";

fn sym_table() -> std::collections::HashMap<u16, char> {
    let mut t: std::collections::HashMap<u16, char> = SYM_LEGENDS.into_iter().collect();
    if let Ok(text) = std::fs::read_to_string(SYM_KEYMAP_FILE) {
        apply_keymap(&mut t, &text);
    }
    t
}

/// Override Sym entries from a loadkeys-style map. Only codes the Sym layer
/// sends are taken: the file also describes the ordinary keys, which the US
/// table already handles.
fn apply_keymap(t: &mut std::collections::HashMap<u16, char>, text: &str) {
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("keycode") else { continue };
        let Some((code, syms)) = rest.split_once('=') else { continue };
        let (Ok(code), Some(sym)) = (code.trim().parse::<u16>(), syms.split_whitespace().next()) else { continue };
        if let (true, Some(c)) = (t.contains_key(&code), keysym_char(sym.trim_start_matches('+'))) {
            t.insert(code, c);
        }
    }
}

/// X/loadkeys keysym name → character, for the names a symbol layer uses.
fn keysym_char(name: &str) -> Option<char> {
    Some(match name {
        "exclam" => '!', "at" => '@', "numbersign" => '#', "dollar" => '$', "percent" => '%',
        "asciicircum" => '^', "ampersand" => '&', "asterisk" => '*', "parenleft" => '(', "parenright" => ')',
        "asciitilde" => '~', "grave" => '`', "underscore" => '_', "minus" => '-', "plus" => '+',
        "equal" => '=', "bracketleft" => '[', "bracketright" => ']', "braceleft" => '{', "braceright" => '}',
        "semicolon" => ';', "colon" => ':', "apostrophe" => '\'', "quotedbl" => '"', "less" => '<',
        "greater" => '>', "backslash" => '\\', "bar" => '|', "comma" => ',', "period" => '.',
        "slash" => '/', "question" => '?', "space" => ' ',
        s if s.chars().count() == 1 => s.chars().next()?,
        _ => return None,
    })
}

/// evdev code → (plain, shifted) character.
fn char_of(code: u16) -> Option<(char, char)> {
    const ROW_Q: &[u8] = b"qwertyuiop";
    const ROW_A: &[u8] = b"asdfghjkl";
    const ROW_Z: &[u8] = b"zxcvbnm";
    Some(match code {
        2..=11 => {
            let i = (code - 2) as usize;
            (b"1234567890"[i] as char, b"!@#$%^&*()"[i] as char)
        }
        12 => ('-', '_'),
        13 => ('=', '+'),
        16..=25 => {
            let c = ROW_Q[(code - 16) as usize] as char;
            (c, c.to_ascii_uppercase())
        }
        26 => ('[', '{'),
        27 => (']', '}'),
        30..=38 => {
            let c = ROW_A[(code - 30) as usize] as char;
            (c, c.to_ascii_uppercase())
        }
        39 => (';', ':'),
        40 => ('\'', '"'),
        41 => ('`', '~'),
        43 => ('\\', '|'),
        44..=50 => {
            let c = ROW_Z[(code - 44) as usize] as char;
            (c, c.to_ascii_uppercase())
        }
        51 => (',', '<'),
        52 => ('.', '>'),
        53 => ('/', '?'),
        57 => (' ', ' '),
        // keypad (num lock assumed on)
        55 => ('*', '*'),
        74 => ('-', '-'),
        78 => ('+', '+'),
        98 => ('/', '/'),
        71 => ('7', '7'),
        72 => ('8', '8'),
        73 => ('9', '9'),
        75 => ('4', '4'),
        76 => ('5', '5'),
        77 => ('6', '6'),
        79 => ('1', '1'),
        80 => ('2', '2'),
        81 => ('3', '3'),
        82 => ('0', '0'),
        83 => ('.', '.'),
        _ => return None,
    })
}

fn special_of(code: u16) -> Option<KeyCode> {
    Some(match code {
        1 => KeyCode::Esc,
        14 => KeyCode::Backspace,
        15 => KeyCode::Tab,
        28 | 96 => KeyCode::Enter,
        59..=68 => KeyCode::F((code - 58) as u8),
        87 => KeyCode::F(11),
        88 => KeyCode::F(12),
        102 => KeyCode::Home,
        103 => KeyCode::Up,
        104 => KeyCode::PageUp,
        105 => KeyCode::Left,
        106 => KeyCode::Right,
        107 => KeyCode::End,
        108 => KeyCode::Down,
        109 => KeyCode::PageDown,
        110 => KeyCode::Insert,
        111 => KeyCode::Delete,
        _ => return None,
    })
}

impl KeyTranslator {
    /// Feed one evdev key event (value: 0 release, 1 press, 2 repeat).
    pub fn feed(&mut self, ev: cz_wasdf::input::KeyEvent) -> Option<Key> {
        let (code, value) = (ev.code, ev.value);
        let down = value != 0;
        let modifier = match code {
            42 => Some(&mut self.lshift),
            54 => Some(&mut self.rshift),
            29 => Some(&mut self.lctrl),
            97 => Some(&mut self.rctrl),
            56 => Some(&mut self.lalt),
            100 => Some(&mut self.ralt),
            125 => Some(&mut self.lmeta),
            126 => Some(&mut self.rmeta),
            _ => None,
        };
        if let Some(m) = modifier {
            *m = down;
            return None;
        }
        if code == 58 {
            if value == 1 {
                self.caps = !self.caps;
            }
            return None;
        }
        // A repeat is a press, as a legacy terminal sends it: wasdf's keymap
        // fires on presses only (a held `s` must keep moving the cursor).
        let kind = match value {
            0 => KeyKind::Release,
            _ => KeyKind::Press,
        };
        let shift_held = self.lshift || self.rshift;
        // The built-in keyboard's Sym layer: the layer keys themselves (Sym
        // KEY_CD, Fn KEY_DVD — the driver switches tables) and Shift's Sym
        // slot (KEY_KPPLUS) say nothing; a slot code is its legend.
        if ev.builtin {
            if matches!(code, 383 | 389 | 78) {
                return None;
            }
            if let Some(&c) = self.sym.get_or_insert_with(sym_table).get(&code) {
                let mods = Mods { ctrl: self.lctrl || self.rctrl, alt: self.lalt || self.ralt, sup: self.lmeta || self.rmeta, ..Mods::NONE };
                return Some(Key { code: KeyCode::Char(c), mods, kind });
            }
        }
        let code = if let Some((plain, shifted)) = char_of(code) {
            let upper = if plain.is_ascii_lowercase() { shift_held ^ self.caps } else { shift_held };
            KeyCode::Char(if upper { shifted } else { plain })
        } else {
            match special_of(code)? {
                KeyCode::Tab if shift_held => KeyCode::BackTab,
                c => c,
            }
        };
        let mods = Mods {
            ctrl: self.lctrl || self.rctrl,
            shift: shift_held && !matches!(code, KeyCode::Char(_)),
            alt: self.lalt || self.ralt,
            sup: self.lmeta || self.rmeta,
            hyper: false,
            meta: false,
        };
        Some(Key { code, mods, kind })
    }
}

#[cfg(test)]
mod key_tests {
    use super::*;
    use cz_wasdf::input::KeyEvent;

    fn press(x: &mut KeyTranslator, code: u16, builtin: bool) -> Option<Key> {
        let k = x.feed(KeyEvent { code, value: 1, builtin });
        x.feed(KeyEvent { code, value: 0, builtin });
        k
    }

    fn ch(k: Option<Key>) -> Option<char> {
        match k?.code {
            KeyCode::Char(c) => Some(c),
            _ => None,
        }
    }

    #[test]
    fn the_sym_layer_types_its_legends() {
        let mut x = KeyTranslator { sym: Some(SYM_LEGENDS.into_iter().collect()), ..Default::default() };
        assert_eq!(press(&mut x, 383, true), None, "Sym itself is silent");
        // Sym+1, Sym+R, Sym+L, Sym+M as the driver sends them
        let got: Vec<_> = [26, 71, 89, 93].iter().map(|&c| ch(press(&mut x, c, true))).collect();
        assert_eq!(got, [Some('!'), Some('-'), Some('|'), Some('?')]);
        // Shift does not change a legend.
        x.feed(KeyEvent { code: 42, value: 1, builtin: true });
        assert_eq!(ch(press(&mut x, 70, true)), Some('_'));
        x.feed(KeyEvent { code: 42, value: 0, builtin: true });
        // Ctrl carries over.
        x.feed(KeyEvent { code: 29, value: 1, builtin: true });
        assert!(press(&mut x, 74, true).is_some_and(|k| k.code == KeyCode::Char('[') && k.mods.ctrl));
    }

    #[test]
    fn an_external_keyboard_keeps_its_own_meaning() {
        let mut x = KeyTranslator { sym: Some(SYM_LEGENDS.into_iter().collect()), ..Default::default() };
        assert_eq!(ch(press(&mut x, 26, false)), Some('['));
        assert_eq!(ch(press(&mut x, 71, false)), Some('7'), "keypad 7");
    }

    #[test]
    fn the_system_keymap_overrides_entries() {
        let mut t: std::collections::HashMap<u16, char> = SYM_LEGENDS.into_iter().collect();
        apply_keymap(&mut t, "# sym\nkeycode 70 = minus\nkeycode  71 = +underscore\nkeycode 30 = a\nkeycode 89 = unknownsym\n");
        assert_eq!((t[&70], t[&71], t[&89]), ('-', '_', '|'));
        assert!(!t.contains_key(&30), "ordinary keys are not taken over");
    }
}

#[cfg(test)]
mod tests {
    use crate::ui::graphics::{self, ImageProtocol, Output, Passthrough, Placement};
    use cz_wasdf::kitty::Kitty;

    fn run(k: &mut Kitty, cmds: &[graphics::Cmd]) {
        for c in cmds {
            let body = c.data.strip_prefix("\x1b_").and_then(|d| d.strip_suffix("\x1b\\")).expect("kitty APC");
            k.command(body.as_bytes(), c.at.unwrap_or((0, 0)), (5, 10));
        }
    }

    /// wasdf's own preview: pixels cross once through shm, the backend maps
    /// them in place, and moving the picture sends no pixels again.
    #[test]
    fn a_preview_travels_through_shm_into_the_backend() {
        let rgb: Vec<u8> = (0..10 * 10 * 3).map(|i| i as u8).collect();
        // A 2x1-cell box of 5x10 px cells is exactly 10x10: no resampling.
        let g = graphics::prepare(ImageProtocol::Kitty, (5, 10), 10, 10, &rgb, 2, 1).unwrap();
        let mut out = Output::new(false);
        let mut k = Kitty::default();

        let cmds = out.frame(&[Placement { x: 3, y: 1, graphic: g.clone() }], Passthrough::default());
        assert!(cmds[0].data.contains(",t=s,"), "transmitted by shm name, not inline");
        assert!(cmds.iter().all(|c| c.data.len() < 128), "only short control strings: {cmds:?}");
        run(&mut k, &cmds);
        assert_eq!(k.placements.len(), 1);
        assert_eq!(k.placements[0].rect(), (15, 10, 10, 10));
        assert_eq!(k.image(g.kitty_id()).unwrap().data.bytes(), &rgb[..], "the pixels wasdf wrote");

        let cmds = out.frame(&[Placement { x: 3, y: 4, graphic: g.clone() }], Passthrough::default());
        assert!(cmds.iter().all(|c| !c.data.contains("a=t")), "a move is no retransmission");
        run(&mut k, &cmds);
        assert_eq!(k.placements.len(), 1);
        assert_eq!(k.placements[0].rect(), (15, 40, 10, 10));

        run(&mut k, &out.frame(&[], Passthrough::default()));
        assert!(k.placements.is_empty() && k.image(g.kitty_id()).is_none(), "freed when gone");
    }
}
