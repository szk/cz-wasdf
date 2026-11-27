//! cz-wasdf — wasdf on the CardputerZero.
//!
//! The application is compiled straight from the `wasdf` submodule; only the
//! device boundary is swapped. Upstream's `app/terminal.rs` (crossterm
//! terminal + key conversion) and `app/event_loop.rs` (crossterm input thread)
//! are replaced by `src/overlay/`, which drive the LCD framebuffer through
//! `cz_wasdf::fbbackend::FbBackend` and read keys from evdev. Every other
//! module is upstream's file, unmodified.
//!
//! cz-wasdf [DIR] [--font F.pcf] [--fb DEV] [--grab] [--check] [--list-extensions DIR]
//!          [--screenshot OUT.png [--keys "s s Enter"]]
//! env: CZ_FONT  CZ_FB (/dev/fb_lcd)  CZ_GRAB=1  CZ_REPEAT=DELAY,PERIOD (ms; 0 = off)

// Same allowance as upstream's main.rs: deliberate spec surface not yet used.
#![allow(dead_code)]

#[path = "../wasdf/crates/wasdf/src"]
mod wasdf {
    pub mod core;
    pub mod exec;
    pub mod extension;
    pub mod fs;
    pub mod runtime;
    pub mod script;
    pub mod services;
    pub mod ui;
    pub mod vfs;

    /// Upstream's `app.rs` facade, with the two device-boundary modules
    /// pointed at the overlay (paths are relative to wasdf's `src/app/`).
    pub mod app {
        pub mod cmdop;
        pub mod defaults;
        pub mod kernel;
        #[path = "../../../../../src/overlay/event_loop.rs"]
        pub mod event_loop;
        #[path = "../../../../../src/overlay/terminal.rs"]
        pub mod terminal;

        pub use event_loop::run;
    }
}

// Upstream code addresses its modules as `crate::core`, `crate::app`, … .
use wasdf::{app, core, exec, extension, fs, runtime, script, services, ui, vfs};

use std::path::PathBuf;
use std::process::ExitCode;

use app::terminal;

fn usage() -> ExitCode {
    eprintln!("usage: cz-wasdf [DIR] [--font F.pcf] [--fb DEV] [--grab] [--check] [--list-extensions DIR] [--screenshot OUT.png [--keys KEYS]]");
    ExitCode::FAILURE
}

/// Print font metrics and coverage of a few glyph classes wasdf relies on.
fn run_check(path: &str) -> ExitCode {
    let font = match cz_wasdf::pcf::Font::load(path) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("font {path}: {e}");
            return ExitCode::FAILURE;
        }
    };
    println!("{path}: glyphs={} ascent={} descent={}", font.glyph_count(), font.ascent, font.descent);
    for (name, c) in [
        ("A", 'A'),
        ("あ", 'あ'),
        ("国", '国'),
        ("한", '한'),
        ("box ─", '\u{2500}'),
        ("box ╭", '\u{256d}'),
        ("block █", '\u{2588}'),
        ("shade ░", '\u{2591}'),
        ("braille", '\u{2800}'),
        ("arrow →", '\u{2192}'),
        ("ellipsis", '\u{2026}'),
    ] {
        match font.glyph(c as u32) {
            Some(g) => println!("{name:<10} U+{:04X} w={} h={} adv={}", c as u32, g.w, g.h, g.adv),
            None => println!("{name:<10} U+{:04X} MISSING", c as u32),
        }
    }
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    let mut cfg = terminal::Config::from_env();
    let mut dir: Option<PathBuf> = None;
    let mut check = false;
    let (mut shot, mut keys): (Option<PathBuf>, String) = (None, String::new());
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--font" => {
                i += 1;
                let Some(v) = args.get(i) else { return usage() };
                cfg.font = v.clone();
            }
            "--fb" => {
                i += 1;
                let Some(v) = args.get(i) else { return usage() };
                cfg.fb = v.clone();
            }
            "--grab" => cfg.grab = true,
            "--screenshot" => {
                i += 1;
                let Some(v) = args.get(i) else { return usage() };
                shot = Some(PathBuf::from(v));
            }
            "--keys" => {
                i += 1;
                let Some(v) = args.get(i) else { return usage() };
                keys = v.clone();
            }
            "--check" => check = true,
            // Headless self-test of the optional-extension loader (upstream).
            "--list-extensions" => {
                let dir = args.get(i + 1).map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
                return list_extensions(&dir);
            }
            a if a.starts_with('-') => return usage(),
            a => dir = Some(PathBuf::from(a)),
        }
        i += 1;
    }
    if check {
        return run_check(&cfg.font);
    }
    terminal::configure(cfg);

    // Launched from APPLaunch the cwd is not meaningful; start in $HOME.
    let cwd = dir
        .filter(|p| p.is_dir())
        .or_else(|| std::env::var_os("HOME").map(PathBuf::from).filter(|p| p.is_dir()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("/"));

    if let Some(out) = shot {
        return match app::event_loop::screenshot(cwd, &out, &keys) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("cz-wasdf: screenshot: {e}");
                ExitCode::FAILURE
            }
        };
    }

    match app::run(cwd) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("cz-wasdf: {e}");
            ExitCode::FAILURE
        }
    }
}

fn list_extensions(dir: &std::path::Path) -> ExitCode {
    let state = core::AppState::new(std::env::temp_dir());
    for ext in extension::loader::load_optional(dir) {
        let cmds: Vec<String> = ext.commands().iter().map(|c| c.name.clone()).collect();
        let res: Vec<String> = ext.resolver_entries().iter().map(|r| r.key.clone()).collect();
        println!("extension {} commands={cmds:?} resolvers={res:?}", ext.id());
        let probe = core::ExtensionIntent {
            extension: ext.id().to_string(),
            intent: "show-info".into(),
            data: core::ExtensionValue::Nil,
        };
        let out = ext.handle_intent(&probe, &state);
        println!("  handle_intent(show-info) -> {out:?}");
    }
    ExitCode::SUCCESS
}
