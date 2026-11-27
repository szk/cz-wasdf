//! cz-wasdf replacement for wasdf's `app/event_loop.rs`.
//!
//! Identical to upstream except at the device boundary: the terminal is the
//! framebuffer (`terminal::Term`), the input thread reads evdev keyboards
//! instead of crossterm events, and the Suspended form gets the terminal by
//! reference. Keep the body of the loop in step with upstream when updating
//! the submodule — `diff wasdf/crates/wasdf/src/app/event_loop.rs` this file.

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::time::{Duration, Instant};

use cz_wasdf::input::Keyboards;

use crate::app::kernel::App;
use crate::app::terminal;
use crate::core::AppEvent;
use crate::services::messages;

pub fn run(cwd: PathBuf) -> io::Result<()> {
    let mut term = terminal::init()?;
    let mut app = App::boot(cwd);
    app.ui.set_cell_px(terminal::cell_px(&mut term));
    app.ui.set_graphics_support(terminal::graphics_support());
    // What graphics are on screen; emits only the changes (ui/graphics.rs).
    // The "terminal" is in-process, so kitty pixels always go through shm.
    let mut graphics = crate::ui::graphics::Output::new(false);

    // While a Suspended child (the editor) runs in the foreground, the input
    // thread must not also deliver keys — otherwise every key typed in it
    // floods the app on return.
    let input_paused = Arc::new(AtomicBool::new(false));

    // Input thread: translate evdev key events into AppEvents (idle while
    // paused). Keyboards that vanish are rescanned, so a USB keyboard can be
    // plugged in later and a missing one never kills the app.
    let tx = app.tx.clone();
    let paused = input_paused.clone();
    let (grab, repeat) = (terminal::config().grab, terminal::config().repeat);
    std::thread::spawn(move || {
        let mut xlat = terminal::KeyTranslator::default();
        let mut kbs: Option<Keyboards> = None;
        let mut reported = false;
        loop {
            if paused.load(Ordering::Relaxed) {
                if let Some(k) = kbs.as_mut() {
                    // Drain so keys typed during the pause do not replay.
                    let _ = k.wait(0);
                }
                std::thread::sleep(Duration::from_millis(40));
                continue;
            }
            let Some(k) = kbs.as_mut() else {
                match Keyboards::open(grab, repeat) {
                    Ok(k) => {
                        messages::global().push(format!("keyboard: {}", k.names().join(", ")), false);
                        kbs = Some(k);
                        reported = false;
                    }
                    Err(e) => {
                        if !reported {
                            messages::global().push(format!("keyboard: {e}"), false);
                            reported = true;
                        }
                        std::thread::sleep(Duration::from_secs(2));
                    }
                }
                continue;
            };
            match k.wait(250) {
                Ok(evs) => {
                    for ev in evs {
                        if let Some(key) = xlat.feed(ev)
                            && tx.send(AppEvent::Key(key)).is_err()
                        {
                            return;
                        }
                    }
                }
                Err(_) => {
                    kbs = None;
                    xlat = terminal::KeyTranslator::default();
                }
            }
        }
    });

    // Render inputs derived from the options, rebuilt only when the options
    // generation moves (doc/ARCHITECTURE.md, Render Contract).
    let mut derived: Option<(u64, Derived)> = None;
    let result = loop {
        // Surface any diagnostic that reached the @/messages log without
        // going through a notice (boot config warnings, loader failures) —
        // before the draw, so it shows this frame, and on every pass
        // (including Tick), so boot diagnostics appear at launch.
        app.surface_new_messages();
        let generation = app.store.generation();
        if derived.as_ref().is_none_or(|(g, _)| *g != generation) {
            let d = Derived::build(&app);
            app.monitor.set_config(d.top.monitor.cadence());
            derived = Some((generation, d));
        }
        let Some((_, d)) = &derived else { unreachable!("built above") };
        if let Err(e) = draw(&mut term, &mut app, d) {
            break Err(e);
        }
        // Graphics go out after the draw, as control strings, and only what
        // changed.
        let cmds = graphics.frame(app.ui.placements(), crate::ui::graphics::take_passthrough());
        if let Err(e) = terminal::write_graphics(&mut term, &cmds) {
            break Err(e);
        }
        app.after_draw();
        if app.should_quit() {
            break Ok(());
        }
        // Sleep until an event or the nearest UI deadline: the live readout's
        // refresh, or the notice expiring.
        let refresh = Duration::from_millis(app.store.get_u32("prop.refresh-ms").max(100) as u64);
        let deadline = app.ui.notice_deadline().map_or(refresh, |d| d.saturating_duration_since(Instant::now()).min(refresh));
        match app.rx.recv_timeout(deadline) {
            Ok(AppEvent::Key(k)) => app.handle_key(k),
            Ok(AppEvent::Async(r)) => app.handle_async(r),
            Ok(AppEvent::Resize(_, _)) | Ok(AppEvent::Tick) | Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break Ok(()),
        }
        // After the event, never before: an extension reacting to something
        // that finished on its own (a PTY child exiting) must see the state
        // this pass produced.
        app.tick();
        if let Some(argv) = app.take_suspend() {
            let cwd = app.cwd();
            input_paused.store(true, Ordering::Relaxed);
            let suspended = terminal::run_suspended(&mut term, &argv, &cwd);
            while app.rx.try_recv().is_ok() {}
            input_paused.store(false, Ordering::Relaxed);
            if let Err(e) = suspended {
                break Err(e);
            }
            // run_suspended cleared the panel: nothing of ours is on it.
            term.backend_mut().kitty_clear();
            graphics.invalidate();
            app.after_suspend();
        }
    };

    terminal::restore(&mut term);
    result
}

/// Headless: boot the app on an in-memory 320x170 LCD, play `keys` (wasdf
/// key names, space-separated: `s s Enter @`), let async work settle after
/// each, and save what the panel shows as a PNG — store screenshots of the
/// real UI, made on any machine.
pub fn screenshot(cwd: PathBuf, out: &std::path::Path, keys: &str) -> io::Result<()> {
    let mut term = terminal::init_memory(320, 170)?;
    let mut app = App::boot(cwd);
    app.ui.set_cell_px(terminal::cell_px(&mut term));
    app.ui.set_graphics_support(terminal::graphics_support());
    let mut graphics = crate::ui::graphics::Output::new(false);
    let mut step = |term: &mut terminal::Term, app: &mut App| -> io::Result<()> {
        // Draw until async results stop arriving (directory reads, previews).
        for _ in 0..20 {
            app.surface_new_messages();
            let d = Derived::build(app);
            app.monitor.set_config(d.top.monitor.cadence());
            draw(term, app, &d)?;
            let cmds = graphics.frame(app.ui.placements(), crate::ui::graphics::take_passthrough());
            terminal::write_graphics(term, &cmds)?;
            app.after_draw();
            match app.rx.recv_timeout(Duration::from_millis(400)) {
                Ok(AppEvent::Async(r)) => app.handle_async(r),
                Ok(_) => {}
                Err(_) => break,
            }
            app.tick();
        }
        Ok(())
    };
    step(&mut term, &mut app)?;
    for tok in keys.split_whitespace() {
        let key = crate::script::codec::parse_key(tok)
            .ok_or_else(|| io::Error::other(format!("--keys: unknown key {tok:?}")))?;
        app.handle_key(key);
        app.tick();
        step(&mut term, &mut app)?;
    }
    let rgb = term.backend_mut().frame_rgb();
    image::save_buffer(out, &rgb, 320, 170, image::ExtendedColorType::Rgb8).map_err(io::Error::other)
}

/// Render one frame.
fn draw(term: &mut terminal::Term, app: &mut App, d: &Derived) -> io::Result<()> {
    let snapshot = app.monitor.snapshot();
    let view = crate::ui::render::View {
        opts: &d.top,
        layouts: &app.layouts,
        options: &app.store,
        keymap: &app.keymap,
        conds: &app.conditions,
        monitor: &snapshot,
    };
    term.draw(|f| app.ui.render(f, &app.state, &app.extensions, &view, &d.theme)).map(|_| ())
}

/// What render needs from the options, built once per options generation.
struct Derived {
    top: crate::ui::top::TopOptions,
    theme: crate::core::Theme,
}

impl Derived {
    fn build(app: &App) -> Self {
        let s = &app.store;
        let top = crate::ui::top::TopOptions {
            border_style: s.get_str("border-style"),
            monitor: crate::ui::top::MonitorOptions::from_store(s),
            scrollbar: crate::ui::chrome::ScrollbarChars {
                thumb: s.get_str("scrollbar-thumb"),
                rail: s.get_str("scrollbar-rail"),
                disabled: s.get_str("scrollbar-disabled"),
            },
            file_row_size_graph: s.get_bool("file-row-size-graph"),
        };
        // Through the projection, not the shared registry: the registry only
        // follows the store when synced, and this is cached per generation.
        let theme = app.theme_source.resolve_active();
        Derived { top, theme }
    }
}
