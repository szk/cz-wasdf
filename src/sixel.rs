//! Tiny sixel codec (decoder, encoder), box-filter resizer and a built-in sample. No dependencies.

pub struct Image {
    pub w: usize,
    pub h: usize,
    pub rgb: Vec<u8>,
}

const MAXD: usize = 2048;

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u32>, // 0 = unset, else 0xFF000000 | rgb
}

impl Canvas {
    fn ensure(&mut self, w: usize, h: usize) -> bool {
        if w > MAXD || h > MAXD {
            return false;
        }
        if w <= self.w && h <= self.h {
            return true;
        }
        let (nw, nh) = (((w + 63) / 64 * 64).max(self.w).min(MAXD), h.max(self.h));
        let mut n = vec![0u32; nw * nh];
        for y in 0..self.h {
            n[y * nw..y * nw + self.w].copy_from_slice(&self.px[y * self.w..(y + 1) * self.w]);
        }
        self.w = nw;
        self.h = nh;
        self.px = n;
        true
    }
}

fn nums(d: &[u8], i: &mut usize) -> Vec<u32> {
    let mut v = Vec::new();
    let mut cur: Option<u32> = None;
    while *i < d.len() {
        match d[*i] {
            c @ b'0'..=b'9' => cur = Some(cur.unwrap_or(0).saturating_mul(10).saturating_add((c - b'0') as u32)),
            b';' => v.push(cur.take().unwrap_or(0)),
            _ => break,
        }
        *i += 1;
    }
    if let Some(c) = cur {
        v.push(c);
    }
    v
}

fn pct(v: u32) -> u8 {
    ((v.min(100) * 255 + 50) / 100) as u8
}

fn hls(h: f32, l: f32, s: f32) -> (u8, u8, u8) {
    let h = (h + 240.0) % 360.0; // sixel: 0 deg = blue
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let hp = h / 60.0;
    let x = c * (1.0 - (hp % 2.0 - 1.0).abs());
    let (r, g, b) = match hp as u32 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let f = |v: f32| ((v + m) * 255.0 + 0.5).clamp(0.0, 255.0) as u8;
    (f(r), f(g), f(b))
}

const VT340: [(u32, u32, u32); 16] = [
    (0, 0, 0), (20, 20, 80), (80, 13, 13), (20, 80, 20), (80, 20, 80), (20, 80, 80), (80, 80, 20), (53, 53, 53),
    (26, 26, 26), (33, 33, 60), (60, 26, 26), (33, 60, 33), (60, 33, 60), (33, 60, 60), (60, 60, 33), (80, 80, 80),
];

/// Accepts a full DCS sequence (ESC P ... q ... ESC \) or bare sixel data.
pub fn decode(data: &[u8]) -> Option<Image> {
    let mut i = 0;
    if data.starts_with(b"\x1bP") || data.first() == Some(&0x90) {
        while i < data.len() && data[i] != b'q' {
            i += 1;
        }
        i += 1;
    }
    let mut pal = [(255u8, 255u8, 255u8); 256];
    for (k, (r, g, b)) in VT340.iter().enumerate() {
        pal[k] = (pct(*r), pct(*g), pct(*b));
    }
    let mut cv = Canvas { w: 0, h: 0, px: Vec::new() };
    let (mut cx, mut cy, mut col, mut rep) = (0usize, 0usize, 0usize, 1usize);
    let (mut maxx, mut maxy) = (0usize, 0usize);
    while let Some(&c) = data.get(i) {
        i += 1;
        match c {
            0x1b | 0x9c => break,
            b'"' => {
                let n = nums(data, &mut i);
                if n.len() >= 4 {
                    cv.ensure(n[2] as usize, n[3] as usize);
                }
            }
            b'#' => {
                let n = nums(data, &mut i);
                if n.len() == 1 {
                    col = n[0] as usize % 256;
                } else if n.len() >= 5 {
                    let k = n[0] as usize % 256;
                    pal[k] = if n[1] == 2 {
                        (pct(n[2]), pct(n[3]), pct(n[4]))
                    } else {
                        hls(n[2] as f32, n[3].min(100) as f32 / 100.0, n[4].min(100) as f32 / 100.0)
                    };
                    col = k;
                }
            }
            b'!' => rep = nums(data, &mut i).first().copied().unwrap_or(1).max(1) as usize,
            b'$' => cx = 0,
            b'-' => {
                cx = 0;
                cy += 6;
            }
            0x3f..=0x7e => {
                let bitsv = c - 0x3f;
                if bitsv != 0 {
                    if !cv.ensure(cx + rep, cy + 6) {
                        break;
                    }
                    let (r, g, b) = pal[col];
                    let v = 0xFF00_0000 | (r as u32) << 16 | (g as u32) << 8 | b as u32;
                    for k in 0..rep {
                        for bit in 0..6 {
                            if bitsv >> bit & 1 != 0 {
                                cv.px[(cy + bit) * cv.w + cx + k] = v;
                                maxy = maxy.max(cy + bit + 1);
                            }
                        }
                    }
                    maxx = maxx.max(cx + rep);
                }
                cx += rep;
                rep = 1;
            }
            _ => {}
        }
    }
    if maxx == 0 || maxy == 0 {
        return None;
    }
    let mut rgb = Vec::with_capacity(maxx * maxy * 3);
    for y in 0..maxy {
        for x in 0..maxx {
            let v = cv.px[y * cv.w + x];
            rgb.extend_from_slice(&[(v >> 16) as u8, (v >> 8) as u8, v as u8]);
        }
    }
    Some(Image { w: maxx, h: maxy, rgb })
}

fn push_run(o: &mut Vec<u8>, ch: u8, n: usize) {
    if n == 0 {
        return;
    }
    if n > 3 {
        o.extend(format!("!{}", n).bytes());
        o.push(ch);
    } else {
        o.extend(std::iter::repeat(ch).take(n));
    }
}

/// Encode RGB as sixel (fixed 6x6x6 = 216 colour cube, run-length compressed).
pub fn encode(img: &Image) -> Vec<u8> {
    let lv = |v: u8| (v as usize * 5 + 127) / 255;
    let idx: Vec<usize> = (0..img.w * img.h)
        .map(|i| lv(img.rgb[i * 3]) * 36 + lv(img.rgb[i * 3 + 1]) * 6 + lv(img.rgb[i * 3 + 2]))
        .collect();
    let mut used = [false; 216];
    for &c in &idx {
        used[c] = true;
    }
    let mut o = format!("\x1bPq\"1;1;{};{}", img.w, img.h).into_bytes();
    for c in (0..216).filter(|&c| used[c]) {
        o.extend(format!("#{};2;{};{};{}", c, c / 36 * 20, c / 6 % 6 * 20, c % 6 * 20).bytes());
    }
    for y0 in (0..img.h).step_by(6) {
        let mut present = [false; 216];
        for y in y0..(y0 + 6).min(img.h) {
            for x in 0..img.w {
                present[idx[y * img.w + x]] = true;
            }
        }
        let list: Vec<usize> = (0..216).filter(|&c| present[c]).collect();
        for (n, &c) in list.iter().enumerate() {
            o.extend(format!("#{}", c).bytes());
            let (mut rc, mut rn) = (0u8, 0usize);
            for x in 0..img.w {
                let mut bits = 0u8;
                for k in 0..6 {
                    let y = y0 + k;
                    if y < img.h && idx[y * img.w + x] == c {
                        bits |= 1 << k;
                    }
                }
                let ch = 0x3f + bits;
                if ch == rc {
                    rn += 1;
                } else {
                    push_run(&mut o, rc, rn);
                    rc = ch;
                    rn = 1;
                }
            }
            push_run(&mut o, rc, rn);
            o.push(if n + 1 == list.len() { b'-' } else { b'$' });
        }
    }
    o.extend_from_slice(b"\x1b\\");
    o
}

/// Built-in 200x150 test picture: gradient, ring and an asymmetric "F" (to spot mirroring).
pub fn sample() -> Image {
    let (w, h) = (200usize, 150usize);
    let mut rgb = vec![0u8; w * h * 3];
    for y in 0..h {
        for x in 0..w {
            let mut c = ((x * 255 / w) as u8, (y * 255 / h) as u8, ((x + y) * 255 / (w + h)) as u8);
            let (dx, dy) = (x as i32 - 140, y as i32 - 75);
            let d2 = dx * dx + dy * dy;
            let f = (x >= 20 && x < 32 && y >= 30 && y < 120)
                || (x >= 20 && x < 70 && y >= 30 && y < 42)
                || (x >= 20 && x < 58 && y >= 66 && y < 78);
            if (d2 >= 40 * 40 && d2 <= 46 * 46) || f {
                c = (255, 255, 255);
            }
            let o = (y * w + x) * 3;
            rgb[o] = c.0;
            rgb[o + 1] = c.1;
            rgb[o + 2] = c.2;
        }
    }
    Image { w, h, rgb }
}

/// Aspect-preserving fit into (mw, mh) using area averaging.
pub fn resize_fit(img: &Image, mw: usize, mh: usize) -> Image {
    let s = (mw as f32 / img.w as f32).min(mh as f32 / img.h as f32);
    let nw = ((img.w as f32 * s) as usize).clamp(1, mw.max(1));
    let nh = ((img.h as f32 * s) as usize).clamp(1, mh.max(1));
    let mut rgb = vec![0u8; nw * nh * 3];
    for dy in 0..nh {
        let (y0, y1) = (dy * img.h / nh, ((dy + 1) * img.h / nh).max(dy * img.h / nh + 1).min(img.h));
        for dx in 0..nw {
            let (x0, x1) = (dx * img.w / nw, ((dx + 1) * img.w / nw).max(dx * img.w / nw + 1).min(img.w));
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for y in y0..y1 {
                for x in x0..x1 {
                    let p = (y * img.w + x) * 3;
                    r += img.rgb[p] as u32;
                    g += img.rgb[p + 1] as u32;
                    b += img.rgb[p + 2] as u32;
                    n += 1;
                }
            }
            let o = (dy * nw + dx) * 3;
            rgb[o] = (r / n) as u8;
            rgb[o + 1] = (g / n) as u8;
            rgb[o + 2] = (b / n) as u8;
        }
    }
    Image { w: nw, h: nh, rgb }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_roundtrip() {
        let a = sample();
        let b = decode(&encode(&a)).unwrap();
        assert_eq!((a.w, a.h), (b.w, b.h));
    }
}
