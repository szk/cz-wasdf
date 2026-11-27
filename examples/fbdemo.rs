//! fbdemo: smoke test for the cz-wasdf framebuffer backend (merged PCF font, sixel, sprites).
//!
//! fbdemo [--font F.pcf] [--sixel FILE|-] [--check] [--bench] [--keys]
//! env: CZ_FONT (/usr/share/APPLaunch/share/font/cz-wasdf.pcf)  CZ_FB (/dev/fb0)  CZ_GRAB=1 (exclusive keyboard)
//! keys: F/X/Z/C or arrow keys = up/down/left/right, Enter = select, Esc = back
//!       (Keys page: press Esc twice to leave)

use cz_wasdf::{fbbackend, pcf, sixel};

use std::collections::VecDeque;
use std::io::{self, Read};
use std::os::unix::io::AsRawFd;
use std::time::{Duration, Instant};
use std::{env, fs, process};

use evdev::{Device, EventType, Key};
use ratatui::backend::Backend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Gauge, List, ListItem, ListState, Paragraph};
use ratatui::{Frame, Terminal};

use fbbackend::{rgb565, FbBackend, KEY};
use pcf::Font;

const DEFAULT_FONT: &str = "/usr/share/APPLaunch/share/font/cz-wasdf.pcf";

#[derive(Clone, Copy, PartialEq)]
enum Page {
    Menu,
    Fonts,
    Cell,
    Pixel,
    Image,
    Keys,
    Bench,
}

const ITEMS: [(&str, Option<Page>); 7] = [
    ("フォント表示", Some(Page::Fonts)),
    ("セルアニメーション", Some(Page::Cell)),
    ("ピクセルアニメーション", Some(Page::Pixel)),
    ("画像 (sixel)", Some(Page::Image)),
    ("キーテスト", Some(Page::Keys)),
    ("ベンチマーク", Some(Page::Bench)),
    ("終了", None),
];

#[derive(Clone, Copy)]
enum Nav {
    Up,
    Down,
    Left,
    Right,
    Enter,
    Back,
}

/// Accept both real arrow keycodes and the F/X/Z/C keys that carry the arrow legends.
fn nav(code: u16) -> Option<Nav> {
    Some(match code {
        103 | 33 => Nav::Up,    // KEY_UP    | KEY_F
        108 | 45 => Nav::Down,  // KEY_DOWN  | KEY_X
        105 | 44 => Nav::Left,  // KEY_LEFT  | KEY_Z
        106 | 46 => Nav::Right, // KEY_RIGHT | KEY_C
        28 | 96 => Nav::Enter,  // KEY_ENTER | KEY_KPENTER
        1 => Nav::Back,         // KEY_ESC
        _ => return None,
    })
}

#[derive(Clone, Copy)]
struct Stats {
    cols: u16,
    rows: u16,
    cw: usize,
    ch: usize,
    w: usize,
    h: usize,
    glyphs: usize,
}

struct Ball {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    hist: VecDeque<(i32, i32)>,
}

struct App {
    page: Page,
    list: ListState,
    st: Stats,
    fps: u32,
    t0: Instant,
    last: Instant,
    m_start: Instant,
    m_cnt: u32,
    m_fps: u32,
    keylog: VecDeque<String>,
    esc_n: u32,
    bench: Vec<String>,
    run_bench: bool,
    quit: bool,
    ball: Ball,
    image: Option<sixel::Image>,
    info: String,
}

fn ball_pix(c: (u8, u8, u8)) -> Vec<u16> {
    let mut v = vec![KEY; 64];
    for y in 0..8 {
        for x in 0..8 {
            let (dx, dy) = (x as f32 - 3.5, y as f32 - 3.5);
            let d = (dx * dx + dy * dy).sqrt();
            if d <= 3.8 {
                let k = 1.0 - d / 8.0;
                v[y * 8 + x] = rgb565((c.0 as f32 * k) as u8, (c.1 as f32 * k) as u8, (c.2 as f32 * k) as u8);
            }
        }
    }
    v
}

impl App {
    fn new(st: Stats, image: Option<sixel::Image>, info: String) -> Self {
        let mut list = ListState::default();
        list.select(Some(0));
        let now = Instant::now();
        App {
            page: Page::Menu,
            list,
            st,
            fps: 30,
            t0: now,
            last: now,
            m_start: now,
            m_cnt: 0,
            m_fps: 0,
            keylog: VecDeque::new(),
            esc_n: 0,
            bench: Vec::new(),
            run_bench: false,
            quit: false,
            ball: Ball { x: 40.0, y: 30.0, vx: 110.0, vy: 75.0, hist: VecDeque::new() },
            image,
            info,
        }
    }

    fn animating(&self) -> bool {
        matches!(self.page, Page::Cell | Page::Pixel)
    }

    fn move_sel(&mut self, d: i32) {
        let n = ITEMS.len() as i32;
        let i = self.list.selected().unwrap_or(0) as i32;
        self.list.select(Some(((i + d).rem_euclid(n)) as usize));
    }

    fn key(&mut self, code: u16, val: i32) {
        if self.keylog.len() >= 12 {
            self.keylog.pop_front();
        }
        self.keylog.push_back(format!("{:>3} {} {:?}", code, val, Key::new(code)));
        if self.page == Page::Keys {
            if code == 1 && val == 1 {
                self.esc_n += 1;
                if self.esc_n >= 2 {
                    self.esc_n = 0;
                    self.page = Page::Menu;
                }
            } else if val == 1 {
                self.esc_n = 0;
            }
            return;
        }
        let Some(n) = nav(code) else { return };
        let (press, rep) = (val == 1, val == 1 || val == 2);
        match (self.page, n) {
            (Page::Menu, Nav::Up) if rep => self.move_sel(-1),
            (Page::Menu, Nav::Down) if rep => self.move_sel(1),
            (Page::Menu, Nav::Enter) if press => match ITEMS[self.list.selected().unwrap_or(0)].1 {
                Some(p) => self.page = p,
                None => self.quit = true,
            },
            (Page::Cell | Page::Pixel, Nav::Left) if rep => self.fps = (self.fps as i32 - 5).clamp(5, 60) as u32,
            (Page::Cell | Page::Pixel, Nav::Right) if rep => self.fps = (self.fps as i32 + 5).clamp(5, 60) as u32,
            (Page::Menu, Nav::Back) if press => self.quit = true,
            (_, Nav::Back) if press => self.page = Page::Menu,
            _ => {}
        }
    }

    fn init_pixel(&mut self, be: &mut FbBackend) {
        let b = &mut self.ball;
        b.hist.clear();
        b.hist.push_back((b.x as i32, b.y as i32));
        be.sprite_set(1, b.x as i32, b.y as i32, 8, 8, ball_pix((90, 60, 60)));
        be.sprite_set(2, b.x as i32, b.y as i32, 8, 8, ball_pix((150, 90, 90)));
        be.sprite_set(3, b.x as i32, b.y as i32, 8, 8, ball_pix((210, 120, 120)));
        be.sprite_set(4, b.x as i32, b.y as i32, 8, 8, ball_pix((255, 255, 80)));
    }

    fn tick(&mut self, now: Instant, be: &mut FbBackend) {
        let dt = now.duration_since(self.last).as_secs_f32().min(0.25);
        self.last = now;
        self.m_cnt += 1;
        if now.duration_since(self.m_start) >= Duration::from_secs(1) {
            self.m_fps = self.m_cnt;
            self.m_cnt = 0;
            self.m_start = now;
        }
        if self.page == Page::Pixel {
            self.step_pixel(dt, be);
        }
    }

    fn step_pixel(&mut self, dt: f32, be: &mut FbBackend) {
        let (cw, ch) = (self.st.cw as f32, self.st.ch as f32);
        let (w, h) = (self.st.w as f32, self.st.h as f32);
        let (l, r, t, b) = (cw + 2.0, w - cw - 10.0, ch * 2.0, h - ch * 3.0 - 8.0);
        let ball = &mut self.ball;
        ball.x += ball.vx * dt;
        ball.y += ball.vy * dt;
        if ball.x < l {
            ball.x = l;
            ball.vx = ball.vx.abs();
        }
        if ball.x > r {
            ball.x = r;
            ball.vx = -ball.vx.abs();
        }
        if ball.y < t {
            ball.y = t;
            ball.vy = ball.vy.abs();
        }
        if ball.y > b {
            ball.y = b;
            ball.vy = -ball.vy.abs();
        }
        ball.hist.push_back((ball.x as i32, ball.y as i32));
        while ball.hist.len() > 10 {
            ball.hist.pop_front();
        }
        for k in 1..=3usize {
            let idx = ball.hist.len().saturating_sub(1 + k * 3);
            let (hx, hy) = ball.hist[idx];
            be.sprite_move(k as u8, hx, hy);
        }
        be.sprite_move(4, ball.x as i32, ball.y as i32);

        // pixel-smooth progress bar along the bottom
        let total = ((w - 2.0 * cw) as usize).max(1);
        let el = self.t0.elapsed().as_secs_f32();
        let bw = (((el % 5.0) / 5.0) * total as f32) as usize + 1;
        let mut pix = Vec::with_capacity(bw * 6);
        for _ in 0..6 {
            for x in 0..bw {
                pix.push(rgb565(40 + (x * 180 / total) as u8, 200, 120));
            }
        }
        be.sprite_set(5, cw as i32, (h - ch * 2.0) as i32, bw, 6, pix);
    }
}

// ------------------------------------------------------------------ UI

fn ui(f: &mut Frame, app: &mut App) {
    match app.page {
        Page::Menu => ui_menu(f, app),
        Page::Fonts => ui_fonts(f, app),
        Page::Cell => ui_cell(f, app),
        Page::Pixel => ui_pixel(f, app),
        Page::Image => ui_image(f, app),
        Page::Keys => ui_keys(f, app),
        Page::Bench => ui_bench(f, app),
    }
}

fn ui_menu(f: &mut Frame, app: &mut App) {
    let a = f.area();
    let items: Vec<ListItem> = ITEMS.iter().map(|(n, _)| ListItem::new(*n)).collect();
    let list = List::new(items)
        .block(Block::bordered().title("cz-wasdf").title_bottom("F/X:移動 Enter:決定 Esc:終了"))
        .highlight_style(Style::new().add_modifier(Modifier::REVERSED))
        .highlight_symbol("> ");
    f.render_stateful_widget(list, a, &mut app.list);
}

fn ui_fonts(f: &mut Frame, app: &mut App) {
    let st = app.st;
    let dim = Style::new().fg(Color::DarkGray);
    // wide glyphs (U+2600.. etc.) must be followed by a space: they spill into the next cell
    let lines = vec![
        Line::from(vec![
            Span::styled("cz-wasdf ", Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
            Span::raw(format!("{}x{} c{}x{} g{}", st.cols, st.rows, st.cw, st.ch, st.glyphs)),
        ]),
        Line::from(vec![Span::styled("ja ", dim), Span::styled("日本語 ひらがな カタカナ 直骨令", Style::new().fg(Color::Yellow))]),
        Line::from(vec![Span::styled("简 ", dim), Span::styled("汉字书写 国际 台湾", Style::new().fg(Color::Green))]),
        Line::from(vec![Span::styled("繁 ", dim), Span::styled("漢字書寫 國際 臺灣", Style::new().fg(Color::LightGreen))]),
        Line::from(vec![Span::styled("한 ", dim), Span::styled("한국어 글꼴 테스트", Style::new().fg(Color::Magenta))]),
        Line::from("The quick brown fox 0123456789"),
        Line::from("\u{2600} \u{2605} \u{2665} \u{266a} \u{2602} \u{2501}\u{2503}\u{254b} \u{2581}\u{2584}\u{2588}\u{258c}"),
        Line::from(vec![
            Span::styled("bold ", Style::new().add_modifier(Modifier::BOLD)),
            Span::styled("under ", Style::new().add_modifier(Modifier::UNDERLINED)),
            Span::styled("rev", Style::new().add_modifier(Modifier::REVERSED)),
        ]),
    ];
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title("Fusion Pixel 10px").title_bottom("Esc:戻る")),
        f.area(),
    );
}

fn ui_cell(f: &mut Frame, app: &mut App) {
    let a = f.area();
    let blk = Block::bordered()
        .title(format!("Cell {}fps (目標 {})", app.m_fps, app.fps))
        .title_bottom("Z/C:fps Esc:戻る");
    let inner = blk.inner(a);
    f.render_widget(blk, a);
    let el = app.t0.elapsed().as_secs_f32();
    let r = Layout::vertical([Constraint::Length(1), Constraint::Length(1), Constraint::Length(1), Constraint::Min(1)]).split(inner);

    let spin = ["|", "/", "-", "\\"][((el * 10.0) as usize) % 4];
    let text: Vec<char> = "Fusion Pixel 10px * cell animation * ratatui on framebuffer * ".chars().collect();
    let off = (el * 12.0) as usize;
    let w = inner.width.saturating_sub(2) as usize;
    let marquee: String = (0..w).map(|i| text[(off + i) % text.len()]).collect();
    f.render_widget(Paragraph::new(format!("{} {}", spin, marquee)), r[0]);

    let ratio = ((el % 4.0) / 4.0) as f64;
    f.render_widget(
        Gauge::default()
            .ratio(ratio)
            .gauge_style(Style::new().fg(Color::Cyan).bg(Color::DarkGray))
            .label(format!("{}%", (ratio * 100.0) as u32)),
        r[1],
    );

    let lv: Vec<char> = " \u{2581}\u{2582}\u{2583}\u{2584}\u{2585}\u{2586}\u{2587}\u{2588}".chars().collect();
    let (bw, bh) = (r[3].width as usize, r[3].height as usize);
    let vals: Vec<usize> = (0..bw)
        .map(|c| (((c as f32 * 0.35 + el * 4.0).sin() + 1.0) / 2.0 * (bh * 8) as f32) as usize)
        .collect();
    let lines: Vec<Line> = (0..bh)
        .map(|ri| {
            let s: String = vals.iter().map(|&v| lv[v.saturating_sub((bh - 1 - ri) * 8).min(8)]).collect();
            let col = if ri * 3 < bh { Color::Red } else if ri * 3 < bh * 2 { Color::Yellow } else { Color::Green };
            Line::from(Span::styled(s, Style::new().fg(col)))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), r[3]);
}

fn ui_pixel(f: &mut Frame, app: &mut App) {
    let a = f.area();
    f.render_widget(
        Block::bordered()
            .title(format!("Pixel {}fps (目標 {})", app.m_fps, app.fps))
            .title_bottom("Z/C:fps Esc:戻る"),
        a,
    );
    f.render_widget(Paragraph::new("sprite: ball+trail / bar"), Rect::new(1, 1, a.width.saturating_sub(2), 1));
}

fn ui_image(f: &mut Frame, app: &mut App) {
    f.render_widget(Block::bordered().title(app.info.clone()).title_bottom("Esc:戻る"), f.area());
}

fn ui_keys(f: &mut Frame, app: &mut App) {
    let lines: Vec<Line> = app.keylog.iter().map(|s| Line::from(s.clone())).collect();
    f.render_widget(
        Paragraph::new(lines).block(Block::bordered().title("code val name").title_bottom("Esc x2:戻る")),
        f.area(),
    );
}

fn ui_bench(f: &mut Frame, app: &mut App) {
    let lines: Vec<Line> = if app.bench.is_empty() {
        vec![Line::from("running... (約5秒)")]
    } else {
        app.bench.iter().map(|s| Line::from(s.clone())).collect()
    };
    f.render_widget(Paragraph::new(lines).block(Block::bordered().title("Bench").title_bottom("Esc:戻る")), f.area());
}

// ------------------------------------------------------------------ bench

fn run_bench(term: &mut Terminal<FbBackend>) -> io::Result<Vec<String>> {
    let mut v = vec![term.backend().fb_info()];
    let secs = term.backend_mut().bench_full(60);
    v.push(format!("full {:.0}fps {:.1}ms/f (flush)", 60.0 / secs, secs * 1000.0 / 60.0));
    v.push(term.backend().vsync_probe());

    let (t, mut px) = (Instant::now(), 0usize);
    for i in 0..120u32 {
        term.draw(|f| f.render_widget(Paragraph::new(format!("{:06}", i * 7919 % 1_000_000)), Rect::new(1, 1, 6, 1)))?;
        px += term.backend().last_flush_px();
    }
    let s = t.elapsed().as_secs_f64();
    v.push(format!("cells {:.0}fps {:.0}us/f {}px/f", 120.0 / s, s * 1e6 / 120.0, px / 120));

    let be = term.backend_mut();
    be.sprite_set(9, 10, 20, 8, 8, ball_pix((255, 255, 0)));
    let (t, mut px) = (Instant::now(), 0usize);
    for i in 0..120i32 {
        be.sprite_move(9, 10 + (i * 2) % 200, 20);
        be.flush()?;
        px += be.last_flush_px();
    }
    let s = t.elapsed().as_secs_f64();
    be.sprite_remove(9);
    v.push(format!("sprite {:.0}fps {:.0}us/f {}px/f", 120.0 / s, s * 1e6 / 120.0, px / 120));
    v.push("flush = mmap copy; panel rate may be lower".to_string());
    let _ = fs::write("/tmp/cz-wasdf-bench.txt", v.join("\n"));
    Ok(v)
}

// ------------------------------------------------------------------ input

fn find_keyboard() -> Option<Device> {
    let mut paths: Vec<_> = fs::read_dir("/dev/input")
        .ok()?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("event")))
        .collect();
    paths.sort();
    for p in paths {
        if let Ok(dev) = Device::open(&p) {
            if dev.supported_keys().map_or(false, |k| k.contains(Key::KEY_ESC) || k.contains(Key::KEY_Q)) {
                unsafe {
                    let fd = dev.as_raw_fd();
                    let fl = libc::fcntl(fd, libc::F_GETFL);
                    if fl >= 0 {
                        libc::fcntl(fd, libc::F_SETFL, fl | libc::O_NONBLOCK);
                    }
                }
                return Some(dev);
            }
        }
    }
    None
}

fn wait_keys(dev: &mut Device, timeout_ms: i32) -> Vec<(u16, i32)> {
    let mut pfd = libc::pollfd { fd: dev.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    match dev.fetch_events() {
        Ok(it) => it.filter(|e| e.event_type() == EventType::KEY).map(|e| (e.code(), e.value())).collect(),
        Err(_) => Vec::new(),
    }
}

fn enter(term: &mut Terminal<FbBackend>, app: &mut App) -> io::Result<()> {
    {
        let be = term.backend_mut();
        be.sprites_clear();
        be.clear_images();
        if app.page == Page::Pixel {
            app.init_pixel(be);
        }
    }
    term.clear()?;
    match app.page {
        Page::Image => {
            if let Some(im) = &app.image {
                let (c, r) = (app.st.cols, app.st.rows);
                term.backend_mut().place_image(1, 1, c.saturating_sub(2), r.saturating_sub(2), im);
            }
        }
        Page::Bench => {
            app.run_bench = true;
            app.bench.clear();
        }
        Page::Keys => app.esc_n = 0,
        _ => {}
    }
    Ok(())
}

fn run_ui(font: Font, image: Option<sixel::Image>, info: String, start: Page) -> io::Result<Vec<String>> {
    let fbdev = env::var("CZ_FB").unwrap_or_else(|_| "/dev/fb_lcd".into());
    let backend = FbBackend::open(&fbdev, font)?;
    let (cols, rows) = backend.cells();
    let (cw, ch) = backend.cell_px();
    let (w, h) = backend.px_size();
    let st = Stats { cols, rows, cw, ch, w, h, glyphs: backend.font().glyph_count() };
    let mut term = Terminal::new(backend)?;
    let mut app = App::new(st, image, info);
    app.page = start;
    enter(&mut term, &mut app)?;

    let mut kb = find_keyboard();
    if env::var("CZ_GRAB").is_ok() {
        if let Some(d) = kb.as_mut() {
            let _ = d.grab();
        }
    }
    let mut next = Instant::now();
    loop {
        if app.run_bench {
            term.draw(|f| ui(f, &mut app))?;
            app.bench = run_bench(&mut term)?;
            app.run_bench = false;
            term.clear()?;
        }
        let now = Instant::now();
        if app.animating() && now >= next {
            app.tick(now, term.backend_mut());
            next += Duration::from_millis(1000 / app.fps.max(1) as u64);
            if next < now {
                next = now;
            }
        }
        term.draw(|f| ui(f, &mut app))?;
        if app.quit {
            break;
        }
        let Some(dev) = kb.as_mut() else {
            std::thread::sleep(Duration::from_secs(5));
            break;
        };
        let timeout = if app.animating() {
            next.saturating_duration_since(Instant::now()).as_millis() as i32
        } else {
            -1
        };
        for (code, val) in wait_keys(dev, timeout) {
            let prev = app.page;
            app.key(code, val);
            if app.page != prev {
                enter(&mut term, &mut app)?;
                next = Instant::now();
            }
        }
    }
    term.backend_mut().sprites_clear();
    term.clear()?;
    Ok(app.bench)
}

fn load_sixel(src: &str) -> Option<sixel::Image> {
    let mut buf = Vec::new();
    if src == "-" {
        io::stdin().read_to_end(&mut buf).ok()?;
    } else {
        buf = fs::read(src).ok()?;
    }
    sixel::decode(&buf)
}

fn run_check(font: &Font) {
    println!("glyphs={} ascent={} descent={}", font.glyph_count(), font.ascent, font.descent);
    for (name, c) in [
        ("A", 'A'), ("あ", 'あ'), ("国", '国'), ("한", '한'), ("box", '\u{2500}'), ("sun", '\u{2600}'),
        ("star", '\u{2605}'), ("low 1/8", '\u{2581}'), ("full", '\u{2588}'), ("left half", '\u{258c}'), ("pua e0b0", '\u{e0b0}'),
    ] {
        match font.glyph(c as u32) {
            Some(g) => println!("{:<10} U+{:04X} w={} h={} adv={}", name, c as u32, g.w, g.h, g.adv),
            None => println!("{:<10} U+{:04X} MISSING", name, c as u32),
        }
    }
}

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut font_path = env::var("CZ_FONT").unwrap_or_else(|_| DEFAULT_FONT.into());
    let (mut sixel_src, mut check, mut start) = (None, false, Page::Menu);
    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--font" => {
                i += 1;
                font_path = args.get(i).cloned().unwrap_or_default();
            }
            "--sixel" => {
                i += 1;
                sixel_src = args.get(i).cloned();
            }
            "--check" => check = true,
            "--bench" => start = Page::Bench,
            "--keys" => start = Page::Keys,
            _ => {
                eprintln!("usage: fbdemo [--font F.pcf] [--sixel FILE|-] [--check] [--bench] [--keys]");
                return;
            }
        }
        i += 1;
    }
    let font = Font::load(&font_path).unwrap_or_else(|e| {
        eprintln!("font: {}", e);
        process::exit(1)
    });
    if check {
        return run_check(&font);
    }
    let (image, info) = match sixel_src.as_deref() {
        Some(p) => match load_sixel(p) {
            Some(im) => {
                let s = format!("img {}x{} {}", im.w, im.h, p);
                (Some(im), s)
            }
            None => (None, format!("img: cannot decode {}", p)),
        },
        None => {
            let six = sixel::encode(&sixel::sample());
            match sixel::decode(&six) {
                Some(im) => {
                    let s = format!("img {}x{} sixel {}B", im.w, im.h, six.len());
                    (Some(im), s)
                }
                None => (None, "img: built-in decode failed".to_string()),
            }
        }
    };
    match run_ui(font, image, info, start) {
        Ok(bench) => {
            for l in bench {
                println!("{}", l);
            }
        }
        Err(e) => {
            eprintln!("cz-wasdf: {}", e);
            process::exit(1);
        }
    }
}
