//! ratatui 0.30 Backend: cells -> RGB565 shadow buffer (PCF bitmap font) -> per-row dirty spans -> /dev/fb0.
//! Extras: sixel image rectangles, pixel-level sprites (colour-keyed overlay), bench helpers.

use std::io;
use std::os::unix::io::AsRawFd;
use std::time::Instant;

use framebuffer::Framebuffer;
use ratatui::backend::{Backend, ClearType, WindowSize};
use ratatui::buffer::Cell;
use ratatui::layout::{Position, Size};
use ratatui::style::{Color, Modifier};
use unicode_width::UnicodeWidthStr;

use crate::pcf::Font;
use crate::sixel::{self, Image};

const DEF_FG: (u8, u8, u8) = (240, 240, 240);
const DEF_BG: (u8, u8, u8) = (10, 14, 30);

/// Transparent colour for sprites (magenta).
pub const KEY: u16 = 0xF81F;

const ANSI16: [(u8, u8, u8); 16] = [
    (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16), (36, 114, 200), (188, 63, 188), (17, 168, 205), (204, 204, 204),
    (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67), (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
];

pub fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 >> 3) << 11) | ((g as u16 >> 2) << 5) | (b as u16 >> 3)
}

fn to565((r, g, b): (u8, u8, u8)) -> u16 {
    rgb565(r, g, b)
}

fn indexed(i: u8) -> (u8, u8, u8) {
    match i {
        0..=15 => ANSI16[i as usize],
        16..=231 => {
            let n = i - 16;
            let l = |v: u8| if v == 0 { 0 } else { 55 + v * 40 };
            (l(n / 36), l(n / 6 % 6), l(n % 6))
        }
        _ => {
            let v = 8 + (i - 232) * 10;
            (v, v, v)
        }
    }
}

fn color_rgb(c: Color, def: (u8, u8, u8)) -> (u8, u8, u8) {
    match c {
        Color::Reset => def,
        Color::Black => ANSI16[0],
        Color::Red => ANSI16[1],
        Color::Green => ANSI16[2],
        Color::Yellow => ANSI16[3],
        Color::Blue => ANSI16[4],
        Color::Magenta => ANSI16[5],
        Color::Cyan => ANSI16[6],
        Color::Gray => ANSI16[7],
        Color::DarkGray => ANSI16[8],
        Color::LightRed => ANSI16[9],
        Color::LightGreen => ANSI16[10],
        Color::LightYellow => ANSI16[11],
        Color::LightBlue => ANSI16[12],
        Color::LightMagenta => ANSI16[13],
        Color::LightCyan => ANSI16[14],
        Color::White => ANSI16[15],
        Color::Rgb(r, g, b) => (r, g, b),
        Color::Indexed(i) => indexed(i),
    }
}

struct Placed {
    cx: usize,
    cy: usize,
    cols: usize,
    rows: usize,
    pix: Vec<u16>,
}

struct Sprite {
    id: u8,
    x: i32,
    y: i32,
    w: usize,
    h: usize,
    pix: Vec<u16>,
}

pub struct FbBackend {
    target: Target,
    font: Font,
    w: usize,
    h: usize,
    line_length: usize,
    bytes_pp: usize,
    cw: usize,
    chh: usize,
    cols: u16,
    rows: u16,
    shadow: Vec<u16>,
    rows_dirty: Vec<(u16, u16)>, // per pixel row: (min x, max x); (MAX,0) = clean
    rowbuf: Vec<u16>,
    last_px: usize,
    images: Vec<Placed>,
    sprites: Vec<Sprite>,
    cursor: Position,
    kitty: crate::kitty::Kitty,
    /// Per text cell: [`NARROW`], [`LEAD`] or [`TRAIL`] of a two-cell glyph —
    /// what a terminal remembers so overwriting either half erases the whole
    /// glyph. ratatui relies on that and does not resend the other half.
    occ: Vec<u8>,
}

const NARROW: u8 = 0;
const LEAD: u8 = 1;
const TRAIL: u8 = 2;

/// Where flushed pixels go: the LCD's framebuffer device, or memory (the
/// same RGB565 layout, for screenshots and tests — no device needed).
enum Target {
    Fb(Framebuffer),
    Mem(Vec<u8>),
}

impl Target {
    fn frame(&mut self) -> &mut [u8] {
        match self {
            Target::Fb(fb) => &mut fb.frame[..],
            Target::Mem(v) => v,
        }
    }
}

impl FbBackend {
    pub fn open(dev: &str, font: Font) -> io::Result<Self> {
        let fb = Framebuffer::new(dev).map_err(|e| io::Error::new(io::ErrorKind::Other, format!("{}: {:?}", dev, e)))?;
        let w = fb.var_screen_info.xres as usize;
        let h = fb.var_screen_info.yres as usize;
        let bpp = fb.var_screen_info.bits_per_pixel;
        if bpp != 16 && bpp != 32 {
            return Err(io::Error::new(io::ErrorKind::Other, format!("unsupported bpp {}", bpp)));
        }
        let line_length = fb.fix_screen_info.line_length as usize;
        Self::build(Target::Fb(fb), font, w, h, line_length, (bpp / 8) as usize)
    }

    /// A `w`×`h` RGB565 frame in memory instead of a device — what the LCD
    /// would show, pixel for pixel. See [`Self::frame_rgb`].
    pub fn memory(w: usize, h: usize, font: Font) -> io::Result<Self> {
        Self::build(Target::Mem(vec![0; w * h * 2]), font, w, h, w * 2, 2)
    }

    /// The last flushed frame as RGB8 (row-major, `w*h*3`).
    pub fn frame_rgb(&mut self) -> Vec<u8> {
        let (w, h, ll, bp) = (self.w, self.h, self.line_length, self.bytes_pp);
        let frame = self.target.frame();
        let mut out = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let o = y * ll + x * bp;
                if bp == 2 {
                    let c = u16::from_le_bytes([frame[o], frame[o + 1]]);
                    let (r, g, b) = (((c >> 11) & 0x1f) as u8, ((c >> 5) & 0x3f) as u8, (c & 0x1f) as u8);
                    out.extend_from_slice(&[(r << 3) | (r >> 2), (g << 2) | (g >> 4), (b << 3) | (b >> 2)]);
                } else {
                    out.extend_from_slice(&[frame[o + 2], frame[o + 1], frame[o]]);
                }
            }
        }
        out
    }

    fn build(target: Target, font: Font, w: usize, h: usize, line_length: usize, bytes_pp: usize) -> io::Result<Self> {
        let cw = font.glyph('A' as u32).map(|g| g.adv).unwrap_or(5).max(1) as usize;
        let chh = (font.ascent + font.descent).max(1) as usize;
        let mut b = FbBackend {
            target,
            font,
            w,
            h,
            line_length,
            bytes_pp,
            cw,
            chh,
            cols: (w / cw) as u16,
            rows: (h / chh) as u16,
            shadow: vec![to565(DEF_BG); w * h],
            rows_dirty: vec![(u16::MAX, 0); h],
            rowbuf: Vec::with_capacity(w),
            last_px: 0,
            images: Vec::new(),
            sprites: Vec::new(),
            cursor: Position::new(0, 0),
            kitty: crate::kitty::Kitty::default(),
            occ: vec![NARROW; (w / cw) * (h / chh)],
        };
        b.mark(0, 0, w - 1, h - 1);
        b.flush()?;
        Ok(b)
    }

    pub fn font(&self) -> &Font {
        &self.font
    }
    pub fn cell_px(&self) -> (usize, usize) {
        (self.cw, self.chh)
    }
    pub fn cells(&self) -> (u16, u16) {
        (self.cols, self.rows)
    }
    pub fn px_size(&self) -> (usize, usize) {
        (self.w, self.h)
    }
    /// Pixels written by the most recent flush.
    pub fn last_flush_px(&self) -> usize {
        self.last_px
    }

    fn mark(&mut self, x0: usize, y0: usize, x1: usize, y1: usize) {
        for y in y0..=y1.min(self.h - 1) {
            let r = &mut self.rows_dirty[y];
            r.0 = r.0.min(x0 as u16);
            r.1 = r.1.max(x1.min(self.w - 1) as u16);
        }
    }

    fn mark_rect_i(&mut self, x: i32, y: i32, w: usize, h: usize) {
        let (x0, y0) = (x.max(0) as usize, y.max(0) as usize);
        let (x1, y1) = ((x + w as i32 - 1).min(self.w as i32 - 1), (y + h as i32 - 1).min(self.h as i32 - 1));
        if x1 < 0 || y1 < 0 || x0 as i32 > x1 || y0 as i32 > y1 {
            return;
        }
        self.mark(x0, y0, x1 as usize, y1 as usize);
    }

    // ---------------------------------------------------------------- sprites (pixel layer)

    /// Create or replace a sprite. `pix` is w*h RGB565, `KEY` = transparent. Drawn above text/images.
    pub fn sprite_set(&mut self, id: u8, x: i32, y: i32, w: usize, h: usize, pix: Vec<u16>) {
        if pix.len() != w * h {
            return;
        }
        if let Some(i) = self.sprites.iter().position(|s| s.id == id) {
            let (ox, oy, ow, oh) = (self.sprites[i].x, self.sprites[i].y, self.sprites[i].w, self.sprites[i].h);
            self.mark_rect_i(ox, oy, ow, oh);
            self.sprites[i] = Sprite { id, x, y, w, h, pix };
        } else {
            self.sprites.push(Sprite { id, x, y, w, h, pix });
        }
        self.mark_rect_i(x, y, w, h);
    }

    pub fn sprite_move(&mut self, id: u8, x: i32, y: i32) {
        if let Some(i) = self.sprites.iter().position(|s| s.id == id) {
            let (ox, oy, w, h) = (self.sprites[i].x, self.sprites[i].y, self.sprites[i].w, self.sprites[i].h);
            if (ox, oy) == (x, y) {
                return;
            }
            self.mark_rect_i(ox, oy, w, h);
            self.sprites[i].x = x;
            self.sprites[i].y = y;
            self.mark_rect_i(x, y, w, h);
        }
    }

    pub fn sprite_remove(&mut self, id: u8) {
        if let Some(i) = self.sprites.iter().position(|s| s.id == id) {
            let s = self.sprites.remove(i);
            self.mark_rect_i(s.x, s.y, s.w, s.h);
        }
    }

    pub fn sprites_clear(&mut self) {
        let old: Vec<Sprite> = self.sprites.drain(..).collect();
        for s in old {
            self.mark_rect_i(s.x, s.y, s.w, s.h);
        }
    }

    // ---------------------------------------------------------------- kitty graphics

    /// Run one kitty graphics command (the APC body after `ESC _`, starting
    /// with `G`) with the cursor at cell `(cx, cy)`. Pixels are not copied
    /// here: the next flush converts them from the image store into the fb.
    pub fn kitty(&mut self, cx: u16, cy: u16, body: &[u8]) {
        for (x, y, w, h) in self.kitty.command(body, (cx, cy), (self.cw, self.chh)) {
            self.mark_rect_i(x, y, w as usize, h as usize);
        }
    }

    /// Drop every kitty image and placement.
    pub fn kitty_clear(&mut self) {
        for (x, y, w, h) in self.kitty.clear() {
            self.mark_rect_i(x, y, w as usize, h as usize);
        }
    }

    // ---------------------------------------------------------------- images

    fn in_image(&self, x: usize, y: usize) -> bool {
        self.images.iter().any(|p| x >= p.cx && x < p.cx + p.cols && y >= p.cy && y < p.cy + p.rows)
    }

    pub fn place_image(&mut self, cx: u16, cy: u16, cols: u16, rows: u16, img: &Image) {
        let (cx, cy, cols, rows) = (cx as usize, cy as usize, cols as usize, rows as usize);
        let (aw, ah) = (cols * self.cw, rows * self.chh);
        if aw == 0 || ah == 0 {
            return;
        }
        let r = sixel::resize_fit(img, aw, ah);
        let (ox, oy) = ((aw - r.w) / 2, (ah - r.h) / 2);
        let mut pix = vec![0u16; aw * ah];
        for y in 0..r.h {
            for x in 0..r.w {
                let p = (y * r.w + x) * 3;
                pix[(oy + y) * aw + ox + x] = to565((r.rgb[p], r.rgb[p + 1], r.rgb[p + 2]));
            }
        }
        self.images.push(Placed { cx, cy, cols, rows, pix });
        self.blit_image(self.images.len() - 1);
    }

    pub fn clear_images(&mut self) {
        self.images.clear();
    }

    fn blit_image(&mut self, idx: usize) {
        let (px, py) = (self.images[idx].cx * self.cw, self.images[idx].cy * self.chh);
        let full = self.images[idx].cols * self.cw;
        let aw = full.min(self.w.saturating_sub(px));
        let ah = (self.images[idx].rows * self.chh).min(self.h.saturating_sub(py));
        if aw == 0 || ah == 0 {
            return;
        }
        for y in 0..ah {
            let src = &self.images[idx].pix[y * full..y * full + aw];
            self.shadow[(py + y) * self.w + px..(py + y) * self.w + px + aw].copy_from_slice(src);
        }
        self.mark(px, py, px + aw - 1, py + ah - 1);
    }

    // ---------------------------------------------------------------- bench helpers

    pub fn fb_info(&self) -> String {
        let name = std::fs::read_to_string("/sys/class/graphics/fb0/name").unwrap_or_default();
        format!("fb {}x{} {}bpp stride{} {}", self.w, self.h, self.bytes_pp * 8, self.line_length, name.trim())
    }

    pub fn vsync_probe(&self) -> String {
        let Target::Fb(fb) = &self.target else { return "WAITFORVSYNC: memory target".to_string() };
        let fd = fb.device.as_raw_fd();
        let mut arg: u32 = 0;
        let t = Instant::now();
        let r = unsafe { libc::ioctl(fd, 0x4004_4620 as libc::c_ulong, &mut arg as *mut u32) };
        if r == 0 {
            format!("WAITFORVSYNC ok ({} ms)", t.elapsed().as_millis())
        } else {
            "WAITFORVSYNC unsupported".to_string()
        }
    }

    /// Flush `frames` full-screen frames of alternating colour; returns elapsed seconds.
    pub fn bench_full(&mut self, frames: usize) -> f64 {
        let t = Instant::now();
        for i in 0..frames {
            let c = if i % 2 == 0 { rgb565(255, 0, 0) } else { rgb565(0, 0, 255) };
            self.shadow.fill(c);
            self.mark(0, 0, self.w - 1, self.h - 1);
            let _ = self.flush();
        }
        t.elapsed().as_secs_f64()
    }

    // ---------------------------------------------------------------- text cells

    /// Terminal wide-glyph rule after painting `n` cells at `(cx, cy)`: a
    /// two-cell glyph whose other half lies outside the painted range is
    /// erased there (to this cell's background), then the range is recorded.
    /// Without it, a CJK glyph scrolled over by narrow text leaves its right
    /// (or left) half behind, since ratatui does not resend an unchanged blank.
    fn settle_wide(&mut self, cx: usize, cy: usize, n: usize, cell: &Cell) {
        let cols = self.cols as usize;
        let row = cy * cols;
        let stale = settle(&mut self.occ[row..row + cols], cx, n);
        // The background this cell is painted with (REVERSED swaps it in from fg).
        let bg = to565(match cell.modifier.contains(Modifier::REVERSED) {
            true => color_rgb(cell.fg, DEF_FG),
            false => color_rgb(cell.bg, DEF_BG),
        });
        for c in stale.into_iter().flatten() {
            if self.in_image(c, cy) {
                continue;
            }
            let (x0, y0) = (c * self.cw, cy * self.chh);
            let (x1, y1) = ((x0 + self.cw).min(self.w), (y0 + self.chh).min(self.h));
            for y in y0..y1 {
                self.shadow[y * self.w + x0..y * self.w + x1].fill(bg);
            }
            self.mark(x0, y0, x1 - 1, y1 - 1);
        }
    }

    /// Returns how many cells the glyph occupies (1 or 2).
    fn paint_cell(&mut self, cx: usize, cy: usize, cell: &Cell) -> usize {
        let sym = cell.symbol();
        let ch = sym.chars().next().unwrap_or(' ');
        // A glyph takes exactly the cells its Unicode width says — the count
        // ratatui laid the row out with. East Asian ambiguous characters
        // (●, ○, ■, ▶, box drawing, …) are one cell even though this CJK font
        // draws them 10px wide; they are squashed into it (see `squash`).
        // Never spilling into the next cell is what keeps a scrolled row
        // clean: nothing is left where ratatui will not repaint.
        let wcells = UnicodeWidthStr::width(sym).clamp(1, 2);
        let m = cell.modifier;
        let (mut fg, mut bg) = (color_rgb(cell.fg, DEF_FG), color_rgb(cell.bg, DEF_BG));
        if m.contains(Modifier::REVERSED) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if m.contains(Modifier::DIM) {
            fg = (fg.0 / 2, fg.1 / 2, fg.2 / 2);
        }
        let (fg, bg) = (to565(fg), to565(bg));
        let (x0, y0) = (cx * self.cw, cy * self.chh);
        if x0 >= self.w || y0 >= self.h {
            return wcells;
        }
        let wpx = (wcells * self.cw).min(self.w - x0);
        let hpx = self.chh.min(self.h - y0);
        let (w, font, shadow) = (self.w, &self.font, &mut self.shadow);

        for y in y0..y0 + hpx {
            shadow[y * w + x0..y * w + x0 + wpx].fill(bg);
        }
        if ch != ' ' && ch != '\0' && !ch.is_control() {
            let bold = m.contains(Modifier::BOLD) as i32;
            match font.glyph(ch as u32).or_else(|| font.default_glyph()) {
                Some(g) => {
                    let top = y0 as i32 + font.ascent - g.ascent;
                    let f = squash(g.adv.max(0) as usize, wcells * self.cw);
                    let left = x0 as i32 + g.left / f as i32;
                    let dcols = (g.w as usize + f - 1) / f;
                    for r in 0..g.h {
                        let y = top + r;
                        if y < y0 as i32 || y >= (y0 + hpx) as i32 {
                            continue;
                        }
                        for dc in 0..dcols {
                            if !(0..f).any(|k| g.get(r as usize, dc * f + k)) {
                                continue;
                            }
                            for dx in 0..=bold {
                                let x = left + dc as i32 + dx;
                                if x >= x0 as i32 && x < (x0 + wpx) as i32 {
                                    shadow[y as usize * w + x as usize] = fg;
                                }
                            }
                        }
                    }
                }
                None => {
                    for y in y0 + 1..y0 + hpx.saturating_sub(1) {
                        for x in x0..x0 + wpx {
                            if y == y0 + 1 || y + 2 == y0 + hpx || x == x0 || x + 1 == x0 + wpx {
                                shadow[y * w + x] = fg;
                            }
                        }
                    }
                }
            }
        }
        if m.contains(Modifier::UNDERLINED) {
            let y = y0 + hpx - 1;
            shadow[y * w + x0..y * w + x0 + wpx].fill(fg);
        }
        if m.contains(Modifier::CROSSED_OUT) {
            let y = y0 + hpx / 2;
            shadow[y * w + x0..y * w + x0 + wpx].fill(fg);
        }
        self.mark(x0, y0, x0 + wpx - 1, y0 + hpx - 1);
        wcells
    }
}

impl Backend for FbBackend {
    type Error = io::Error;

    fn draw<'a, I>(&mut self, content: I) -> io::Result<()>
    where
        I: Iterator<Item = (u16, u16, &'a Cell)>,
    {
        for (x, y, cell) in content {
            if x >= self.cols || y >= self.rows || self.in_image(x as usize, y as usize) {
                continue;
            }
            let n = self.paint_cell(x as usize, y as usize, cell);
            self.settle_wide(x as usize, y as usize, n, cell);
        }
        Ok(())
    }

    fn hide_cursor(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn show_cursor(&mut self) -> io::Result<()> {
        Ok(())
    }
    fn get_cursor_position(&mut self) -> io::Result<Position> {
        Ok(self.cursor)
    }
    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> io::Result<()> {
        self.cursor = position.into();
        Ok(())
    }

    fn clear(&mut self) -> io::Result<()> {
        self.shadow.fill(to565(DEF_BG));
        self.occ.fill(NARROW);
        for i in 0..self.images.len() {
            self.blit_image(i);
        }
        self.mark(0, 0, self.w - 1, self.h - 1);
        Ok(())
    }

    fn clear_region(&mut self, clear_type: ClearType) -> io::Result<()> {
        match clear_type {
            ClearType::All => self.clear(),
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "only ClearType::All is supported")),
        }
    }

    fn size(&self) -> io::Result<Size> {
        Ok(Size::new(self.cols, self.rows))
    }

    fn window_size(&mut self) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns_rows: Size::new(self.cols, self.rows),
            pixels: Size::new(self.w as u16, self.h as u16),
        })
    }

    /// Per dirty row span: text pixels come from the shadow buffer, picture
    /// pixels straight from the kitty image store (the shm/file mapping) —
    /// each converted once into the framebuffer, no intermediate copy.
    fn flush(&mut self) -> io::Result<()> {
        let FbBackend { target, w, h, line_length: ll, bytes_pp: bp, shadow, rows_dirty, rowbuf, sprites, kitty, last_px, .. } = self;
        let (w, h, ll, bp) = (*w, *h, *ll, *bp);
        let frame: &mut [u8] = target.frame();
        let mut px = 0usize;
        let mut covers: Vec<(usize, usize, usize)> = Vec::new(); // (x0, x1, placement)
        let mut sorted: Vec<(usize, usize)> = Vec::new();
        for y in 0..h {
            let (a, b) = rows_dirty[y];
            if a > b {
                continue;
            }
            rows_dirty[y] = (u16::MAX, 0);
            let (x0, x1) = (a as usize, (b as usize).min(w - 1));
            if y * ll + (x1 + 1) * bp > frame.len() {
                continue;
            }
            px += x1 - x0 + 1;
            let yi = y as i32;
            covers.clear();
            for (i, p) in kitty.placements.iter().enumerate() {
                if yi < p.y || yi >= p.y + p.dh as i32 {
                    continue;
                }
                let (ca, cb) = (p.x.max(x0 as i32), (p.x + p.dw as i32 - 1).min(x1 as i32));
                if ca <= cb {
                    covers.push((ca as usize, cb as usize, i));
                }
            }
            // Text where no picture covers the span.
            sorted.clear();
            sorted.extend(covers.iter().map(|c| (c.0, c.1)));
            sorted.sort_unstable();
            let mut x = x0;
            for &(ca, cb) in sorted.iter().chain(std::iter::once(&(x1 + 1, x1 + 1))) {
                if ca > x {
                    text_span(frame, shadow, sprites, rowbuf, w, y, x, ca - 1, y * ll, bp);
                }
                x = x.max(cb + 1);
            }
            // Pictures, bottom to top.
            for &(ca, cb, i) in &covers {
                let p = &kitty.placements[i];
                if let Some(img) = kitty.image(p.img) {
                    picture_span(frame, shadow, img, p, w, y, ca, cb, y * ll, bp);
                }
            }
        }
        *last_px = px;
        Ok(())
    }
}

/// How many source columns fold into one drawn column so a glyph `adv` px
/// wide fits `room` px (1 = drawn as is). Folding ORs the columns together,
/// so thin strokes survive the halving.
fn squash(adv: usize, room: usize) -> usize {
    if room == 0 || adv <= room { 1 } else { adv.div_ceil(room) }
}

/// The wide-glyph bookkeeping for one row: record `n` cells painted at `cx`
/// and return the cells outside them that held the other half of a two-cell
/// glyph now cut in two — those must be erased, as a terminal would.
fn settle(occ: &mut [u8], cx: usize, n: usize) -> [Option<usize>; 2] {
    let cols = occ.len();
    let end = (cx + n).min(cols);
    let mut stale = [None, None];
    if occ[cx] == TRAIL && cx > 0 {
        stale[0] = Some(cx - 1);
    }
    if occ[end - 1] == LEAD && end < cols {
        stale[1] = Some(end);
    }
    for c in stale.iter().flatten() {
        occ[*c] = NARROW;
    }
    let wide = end - cx == 2;
    occ[cx] = if wide { LEAD } else { NARROW };
    if wide {
        occ[cx + 1] = TRAIL;
    }
    stale
}

#[inline]
fn put565(frame: &mut [u8], o: usize, bp: usize, c: u16) {
    if bp == 2 {
        frame[o] = c as u8;
        frame[o + 1] = (c >> 8) as u8;
    } else {
        let (r, g, b) = (((c >> 11) & 0x1f) as u8, ((c >> 5) & 0x3f) as u8, (c & 0x1f) as u8);
        frame[o] = (b << 3) | (b >> 2);
        frame[o + 1] = (g << 2) | (g >> 4);
        frame[o + 2] = (r << 3) | (r >> 2);
        frame[o + 3] = 0xff;
    }
}

#[inline]
fn put_rgb(frame: &mut [u8], o: usize, bp: usize, r: u8, g: u8, b: u8) {
    if bp == 2 {
        let c = rgb565(r, g, b);
        frame[o] = c as u8;
        frame[o + 1] = (c >> 8) as u8;
    } else {
        frame[o] = b;
        frame[o + 1] = g;
        frame[o + 2] = r;
        frame[o + 3] = 0xff;
    }
}

/// Shadow pixels `[x0, x1]` of row `y` into the framebuffer; through the row
/// buffer only when a sprite crosses the span.
#[allow(clippy::too_many_arguments)]
fn text_span(frame: &mut [u8], shadow: &[u16], sprites: &[Sprite], rowbuf: &mut Vec<u16>, w: usize, y: usize, x0: usize, x1: usize, row_o: usize, bp: usize) {
    let src = &shadow[y * w + x0..=y * w + x1];
    let yi = y as i32;
    let crossing = sprites.iter().any(|sp| yi >= sp.y && yi < sp.y + sp.h as i32 && sp.x <= x1 as i32 && sp.x + sp.w as i32 > x0 as i32);
    let mut o = row_o + x0 * bp;
    if !crossing {
        for &c in src {
            put565(frame, o, bp, c);
            o += bp;
        }
        return;
    }
    rowbuf.clear();
    rowbuf.extend_from_slice(src);
    for sp in sprites {
        if yi < sp.y || yi >= sp.y + sp.h as i32 {
            continue;
        }
        let r = (yi - sp.y) as usize;
        for sx in sp.x.max(x0 as i32)..=(sp.x + sp.w as i32 - 1).min(x1 as i32) {
            let p = sp.pix[r * sp.w + (sx - sp.x) as usize];
            if p != KEY {
                rowbuf[sx as usize - x0] = p;
            }
        }
    }
    for &c in rowbuf.iter() {
        put565(frame, o, bp, c);
        o += bp;
    }
}

/// Placement pixels `[x0, x1]` of row `y`, sampled from the image store
/// (nearest neighbour when scaled), written straight into the framebuffer.
/// RGBA blends over the shadow.
#[allow(clippy::too_many_arguments)]
fn picture_span(frame: &mut [u8], shadow: &[u16], img: &crate::kitty::Image, p: &crate::kitty::Placement, w: usize, y: usize, x0: usize, x1: usize, row_o: usize, bp: usize) {
    let data = img.data.bytes();
    let ib = img.bpp as usize;
    let sy = p.sy as usize + (y as i32 - p.y) as usize * p.sh as usize / p.dh as usize;
    let row = sy * img.w as usize;
    let mut o = row_o + x0 * bp;
    for x in x0..=x1 {
        let dx = (x as i32 - p.x) as usize;
        let sx = p.sx as usize + if p.sw == p.dw { dx } else { dx * p.sw as usize / p.dw as usize };
        let s = (row + sx) * ib;
        let Some(px) = data.get(s..s + ib) else { break };
        if ib == 4 && px[3] != 255 {
            let bg = shadow[y * w + x];
            let a = px[3] as u32;
            let (br, bgc, bb) = ((((bg >> 11) & 0x1f) << 3) as u32, (((bg >> 5) & 0x3f) << 2) as u32, ((bg & 0x1f) << 3) as u32);
            let mix = |f: u8, b: u32| ((f as u32 * a + b * (255 - a)) / 255) as u8;
            put_rgb(frame, o, bp, mix(px[0], br), mix(px[1], bgc), mix(px[2], bb));
        } else {
            put_rgb(frame, o, bp, px[0], px[1], px[2]);
        }
        o += bp;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kitty::Kitty;

    fn font() -> Font {
        Font::load(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/fonts/font.pcf")).expect("assets/fonts/font.pcf")
    }

    /// Draw each frame's lines in turn (as a scrolling row would change) and
    /// return the final pixels.
    fn render(frames: &[&[&str]]) -> Vec<u8> {
        use ratatui::widgets::Paragraph;
        let mut term = ratatui::Terminal::new(FbBackend::memory(80, 40, font()).unwrap()).unwrap();
        for lines in frames {
            let text: Vec<ratatui::text::Line> = lines.iter().map(|l| ratatui::text::Line::from(*l)).collect();
            term.draw(|f| f.render_widget(Paragraph::new(text), f.area())).unwrap();
        }
        term.backend_mut().frame_rgb()
    }

    /// Whatever came before, the screen must equal a fresh draw of the last
    /// frame — no half glyph, no squashed-glyph spill left behind.
    #[test]
    fn scrolled_text_leaves_no_residue() {
        for history in [
            &[&["日本語"][..], &["ab c  "][..]][..], // wide → narrow + blanks
            &[&["●○■▶"][..], &["a b "][..]][..],    // ambiguous → narrow + blanks
            &[&[" 日本"][..], &["日本 "][..]][..],   // wide shifted left a cell
            &[&["日本"][..], &[" a  "][..]][..],     // narrow on a trailing half
        ] {
            let last = history[history.len() - 1];
            assert!(render(history) == render(&[last]), "residue after {history:?}");
        }
    }

    #[test]
    fn an_ambiguous_glyph_stays_inside_its_cell() {
        // "●" then "x" in the next cell: the ● must not spill under the x.
        let both = render(&[&["●x"]]);
        let x_only = render(&[&[" x"]]);
        let cw = font().glyph('A' as u32).unwrap().adv as usize;
        let col = |px: &[u8], x0: usize| -> Vec<u8> { (0..10).flat_map(|y| px[(y * 80 + x0) * 3..(y * 80 + x0 + cw) * 3].to_vec()).collect() };
        assert!(col(&both, cw) == col(&x_only, cw), "the x cell is untouched by ●");
        assert!(col(&both, 0) != col(&x_only, 0), "and ● did draw in its own cell");
    }

    #[test]
    fn an_ambiguous_glyph_is_squashed_into_its_one_cell() {
        // ● is width 1 to ratatui, 10px wide in the CJK font: halve it into 5px.
        assert_eq!(UnicodeWidthStr::width("●"), 1);
        assert_eq!(squash(10, 5), 2);
        // A real wide glyph (日, width 2) has two cells of room: drawn as is.
        assert_eq!(UnicodeWidthStr::width("日"), 2);
        assert_eq!(squash(10, 10), 1);
        assert_eq!(squash(5, 5), 1, "latin is untouched");
        assert_eq!(squash(11, 5), 3);
    }

    #[test]
    fn narrow_text_over_a_wide_glyph_erases_its_other_half() {
        // "日" at 2..4, then the row scrolls: "a" lands on 2, its blank on 3
        // is unchanged for ratatui and never sent — 3 must be erased now.
        let mut occ = vec![NARROW; 6];
        assert_eq!(settle(&mut occ, 2, 2), [None, None]);
        assert_eq!(occ, [0, 0, LEAD, TRAIL, 0, 0]);
        assert_eq!(settle(&mut occ, 2, 1), [None, Some(3)]);
        assert_eq!(occ, [0; 6]);
    }

    #[test]
    fn a_shifted_wide_glyph_erases_the_old_one() {
        let mut occ = vec![NARROW; 6];
        settle(&mut occ, 2, 2);
        // One column left: the new glyph covers 1..3, the old right half at 3 goes.
        assert_eq!(settle(&mut occ, 1, 2), [None, Some(3)]);
        assert_eq!(occ, [0, LEAD, TRAIL, 0, 0, 0]);
        // Narrow text on the trailing half: the leading half goes.
        assert_eq!(settle(&mut occ, 2, 1), [Some(1), None]);
        assert_eq!(occ, [0; 6]);
    }

    #[test]
    fn a_wide_glyph_in_the_last_column_is_narrow() {
        let mut occ = vec![NARROW; 3];
        settle(&mut occ, 2, 2);
        assert_eq!(occ, [0, 0, 0]);
    }

    /// A 2x1 RGB picture scaled to 4x1 lands in an RGB565 row as-is, and the
    /// text span around it comes from the shadow.
    #[test]
    fn compose_writes_text_and_picture_straight_into_the_frame() {
        let mut k = Kitty::default();
        // 2x1: red, blue; placed at cell (1,0) with 5x10 cells, scaled to 4 px wide.
        k.command(b"Ga=T,f=24,s=2,v=1,w=2,h=1,c=1,r=1;/wAAAAD/", (0, 0), (4, 1));
        let p = k.placements[0];
        assert_eq!(p.rect(), (0, 0, 4, 1));
        let (w, bp) = (6usize, 2usize);
        let shadow = vec![rgb565(0, 255, 0); w];
        let mut frame = vec![0u8; w * bp];
        let mut rowbuf = Vec::new();
        text_span(&mut frame, &shadow, &[], &mut rowbuf, w, 0, 4, 5, 0, bp);
        picture_span(&mut frame, &shadow, k.image(p.img).unwrap(), &p, w, 0, 0, 3, 0, bp);
        let px: Vec<u16> = frame.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        let (r, b, g) = (rgb565(255, 0, 0), rgb565(0, 0, 255), rgb565(0, 255, 0));
        assert_eq!(px, vec![r, r, b, b, g, g]);
    }
}
