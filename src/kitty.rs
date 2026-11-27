//! Kitty graphics protocol for the framebuffer backend.
//!
//! The data path is built for video: an image transmitted through shared
//! memory (`t=s`) or a file (`t=f`, `t=t`) is **mapped, not read** — the
//! mapping itself is the image store, and the name is unlinked at once as the
//! protocol asks. `FbBackend::flush` then converts straight from the mapping
//! into the framebuffer: one copy from shm to fb, nothing in between.
//! Inline (`t=d`, base64) and PNG (`f=100`) data are decoded once into memory.
//!
//! Supported: `a=t/T/p/d/q`, `f=24/32/100`, `t=d/s/f/t` with `S`/`O`, chunked
//! `m=1`, `i`/`p` ids, source rect `x,y,w,h`, cell offset `X,Y`, scaling by
//! `c,r`. Not supported (the command is ignored): `o=z` compression, animation
//! frames, unicode placeholders, relative placements, z-index (placements
//! always draw above text, later ones on top).

use std::collections::HashMap;
use std::ffi::CString;

/// Pixel rect `(x, y, w, h)` on the screen that must be redrawn.
pub type Dirty = (i32, i32, u32, u32);

pub enum Store {
    Map { ptr: *mut u8, map_len: usize, off: usize, len: usize },
    Owned(Vec<u8>),
}

// SAFETY: the mapping is owned by the Store and only read.
unsafe impl Send for Store {}

impl Store {
    pub fn bytes(&self) -> &[u8] {
        match self {
            // SAFETY: ptr..ptr+map_len is a live read mapping; off+len <= map_len.
            Store::Map { ptr, off, len, .. } => unsafe { std::slice::from_raw_parts(ptr.add(*off), *len) },
            Store::Owned(v) => v,
        }
    }

    /// Keep only the first `n` bytes in view.
    fn narrow(&mut self, n: usize) {
        match self {
            Store::Map { len, .. } => *len = (*len).min(n),
            Store::Owned(v) => v.truncate(n),
        }
    }

    /// Map `fd` read-only: `[off, off+len)`, `len` = rest of the object if 0.
    fn map(fd: libc::c_int, off: usize, len: usize) -> Option<Store> {
        // SAFETY: fstat/mmap on an fd the caller owns; failure is checked.
        unsafe {
            let mut st: libc::stat = std::mem::zeroed();
            if libc::fstat(fd, &mut st) != 0 {
                return None;
            }
            let size = st.st_size as usize;
            let len = if len == 0 { size.checked_sub(off)? } else { len };
            let map_len = off.checked_add(len)?;
            if len == 0 || map_len > size {
                return None;
            }
            let p = libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ, libc::MAP_SHARED, fd, 0);
            if p == libc::MAP_FAILED {
                return None;
            }
            Some(Store::Map { ptr: p as *mut u8, map_len, off, len })
        }
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        if let Store::Map { ptr, map_len, .. } = *self {
            // SAFETY: unmapping exactly what `map` mapped.
            unsafe { libc::munmap(ptr as *mut libc::c_void, map_len) };
        }
    }
}

pub struct Image {
    pub w: u32,
    pub h: u32,
    /// 3 (RGB) or 4 (RGBA).
    pub bpp: u8,
    pub data: Store,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub img: u32,
    pub pid: u32,
    /// Top-left on screen, pixels.
    pub x: i32,
    pub y: i32,
    /// Size on screen, pixels.
    pub dw: u32,
    pub dh: u32,
    /// Source rect in the image.
    pub sx: u32,
    pub sy: u32,
    pub sw: u32,
    pub sh: u32,
}

impl Placement {
    pub fn rect(&self) -> Dirty {
        (self.x, self.y, self.dw, self.dh)
    }
    fn covers(&self, o: &Placement) -> bool {
        self.x <= o.x && self.y <= o.y && self.x + self.dw as i32 >= o.x + o.dw as i32 && self.y + self.dh as i32 >= o.y + o.dh as i32
    }
}

struct Keys(HashMap<u8, String>);

impl Keys {
    fn parse(s: &str) -> Keys {
        Keys(s.split(',').filter_map(|kv| kv.split_once('=')).filter_map(|(k, v)| Some((*k.as_bytes().first()?, v.to_string()))).collect())
    }
    fn ch(&self, k: u8, def: u8) -> u8 {
        self.0.get(&k).and_then(|v| v.bytes().next()).unwrap_or(def)
    }
    fn num(&self, k: u8) -> u32 {
        self.0.get(&k).and_then(|v| v.parse().ok()).unwrap_or(0)
    }
    fn int(&self, k: u8) -> i32 {
        self.0.get(&k).and_then(|v| v.parse().ok()).unwrap_or(0)
    }
}

const ANON: u32 = 0x8000_0000;

#[derive(Default)]
pub struct Kitty {
    images: HashMap<u32, Image>,
    /// In draw order: later on top.
    pub placements: Vec<Placement>,
    /// A chunked (`m=1`) transmission in progress: its first keys and the
    /// base64 so far.
    pending: Option<(String, Vec<u8>)>,
    next_anon: u32,
}

impl Kitty {
    pub fn image(&self, id: u32) -> Option<&Image> {
        self.images.get(&id)
    }

    /// Drop everything; returns the rects that showed something.
    pub fn clear(&mut self) -> Vec<Dirty> {
        self.images.clear();
        self.pending = None;
        self.placements.drain(..).map(|p| p.rect()).collect()
    }

    /// Run one command (the APC body after `ESC _`, starting with `G`) with
    /// the cursor at `cell`, cells being `cell_px` pixels. Returns what to
    /// redraw.
    pub fn command(&mut self, body: &[u8], cell: (u16, u16), cell_px: (usize, usize)) -> Vec<Dirty> {
        let Some(body) = body.strip_prefix(b"G") else { return Vec::new() };
        let (keys, payload) = match body.iter().position(|&b| b == b';') {
            Some(i) => (&body[..i], &body[i + 1..]),
            None => (body, &b""[..]),
        };
        let Ok(keys) = std::str::from_utf8(keys) else { return Vec::new() };

        // A continuation chunk carries only m= (and maybe q=).
        if let Some((first, mut data)) = self.pending.take() {
            data.extend_from_slice(payload);
            if Keys::parse(keys).num(b'm') == 1 {
                self.pending = Some((first, data));
                return Vec::new();
            }
            return self.run(Keys::parse(&first), &data, cell, cell_px);
        }
        let k = Keys::parse(keys);
        if k.num(b'm') == 1 && k.ch(b't', b'd') == b'd' {
            self.pending = Some((keys.to_string(), payload.to_vec()));
            return Vec::new();
        }
        self.run(k, payload, cell, cell_px)
    }

    fn run(&mut self, k: Keys, payload: &[u8], cell: (u16, u16), cell_px: (usize, usize)) -> Vec<Dirty> {
        let mut dirty = Vec::new();
        match k.ch(b'a', b't') {
            a @ (b't' | b'T') => {
                let Some(img) = load(&k, payload) else {
                    // A frame whose shm is already gone (we unlinked it while
                    // the child was still writing): our mapping holds its
                    // pixels, so just show the placements there again.
                    if a == b'T' {
                        dirty.extend(self.placements.iter().map(|p| p.rect()));
                    }
                    return dirty;
                };
                let id = match k.num(b'i') {
                    0 => {
                        self.next_anon = self.next_anon.wrapping_add(1);
                        ANON | (self.next_anon & !ANON)
                    }
                    i => i,
                };
                // Retransmitting an id replaces the image and its placements.
                self.remove(&mut dirty, |p| p.img == id);
                self.images.insert(id, img);
                if a == b'T' {
                    self.place(&mut dirty, id, &k, cell, cell_px);
                }
            }
            b'p' => {
                let id = k.num(b'i');
                if self.images.contains_key(&id) {
                    self.place(&mut dirty, id, &k, cell, cell_px);
                }
            }
            b'd' => {
                let (i, p) = (k.num(b'i'), k.num(b'p'));
                let d = k.ch(b'd', b'a');
                match d.to_ascii_lowercase() {
                    b'a' => self.remove(&mut dirty, |_| true),
                    b'i' => self.remove(&mut dirty, |pl| pl.img == i && (p == 0 || pl.pid == p)),
                    b'c' => {
                        let (x, y) = (cell.0 as i32 * cell_px.0 as i32, cell.1 as i32 * cell_px.1 as i32);
                        self.remove(&mut dirty, |pl| x >= pl.x && x < pl.x + pl.dw as i32 && y >= pl.y && y < pl.y + pl.dh as i32)
                    }
                    _ => {}
                }
                // Uppercase also frees the data once nothing shows it.
                let used: Vec<u32> = self.placements.iter().map(|p| p.img).collect();
                match d {
                    b'A' => self.images.retain(|id, _| used.contains(id)),
                    b'I' if !used.contains(&i) => {
                        self.images.remove(&i);
                    }
                    _ => {}
                }
            }
            _ => {} // q (no reply channel), animation, … : ignored
        }
        self.gc();
        dirty
    }

    fn place(&mut self, dirty: &mut Vec<Dirty>, id: u32, k: &Keys, cell: (u16, u16), cell_px: (usize, usize)) {
        let Some(img) = self.images.get(&id) else { return };
        let (cw, ch) = (cell_px.0 as u32, cell_px.1 as u32);
        let (sx, sy) = (k.num(b'x').min(img.w), k.num(b'y').min(img.h));
        let sw = match k.num(b'w') {
            0 => img.w - sx,
            w => w.min(img.w - sx),
        };
        let sh = match k.num(b'h') {
            0 => img.h - sy,
            h => h.min(img.h - sy),
        };
        if sw == 0 || sh == 0 {
            return;
        }
        let (c, r) = (k.num(b'c'), k.num(b'r'));
        let (dw, dh) = match (c, r) {
            (0, 0) => (sw, sh),
            (c, 0) => (c * cw, (c * cw * sh / sw).max(1)),
            (0, r) => ((r * ch * sw / sh).max(1), r * ch),
            (c, r) => (c * cw, r * ch),
        };
        let pl = Placement {
            img: id,
            pid: k.num(b'p'),
            x: cell.0 as i32 * cw as i32 + k.int(b'X'),
            y: cell.1 as i32 * ch as i32 + k.int(b'Y'),
            dw,
            dh,
            sx,
            sy,
            sw,
            sh,
        };
        // Same placement id replaces; anything the new one hides entirely is
        // dropped too — a video stream of anonymous frames stays one deep.
        self.remove(dirty, |o| (pl.pid != 0 && o.img == pl.img && o.pid == pl.pid) || pl.covers(o));
        dirty.push(pl.rect());
        self.placements.push(pl);
    }

    fn remove(&mut self, dirty: &mut Vec<Dirty>, mut f: impl FnMut(&Placement) -> bool) {
        self.placements.retain(|p| {
            let gone = f(p);
            if gone {
                dirty.push(p.rect());
            }
            !gone
        });
    }

    /// Anonymous images live only as long as a placement shows them.
    fn gc(&mut self) {
        let used: Vec<u32> = self.placements.iter().map(|p| p.img).collect();
        self.images.retain(|id, _| *id & ANON == 0 || used.contains(id));
    }
}

/// Load the pixels a transmit command refers to.
fn load(k: &Keys, payload: &[u8]) -> Option<Image> {
    if k.0.contains_key(&b'o') {
        return None; // compression unsupported
    }
    let (off, size) = (k.num(b'O') as usize, k.num(b'S') as usize);
    let data = match k.ch(b't', b'd') {
        b'd' => Store::Owned(base64(payload)?),
        b's' => {
            let name = CString::new(base64(payload)?).ok()?;
            // SAFETY: open, map, close; the mapping outlives the fd.
            unsafe {
                let fd = libc::shm_open(name.as_ptr(), libc::O_RDONLY, 0);
                if fd < 0 {
                    return None;
                }
                let m = Store::map(fd, off, size);
                libc::close(fd);
                libc::shm_unlink(name.as_ptr());
                m?
            }
        }
        t @ (b'f' | b't') => {
            let path = String::from_utf8(base64(payload)?).ok()?;
            let file = std::fs::File::open(&path).ok()?;
            let m = Store::map(std::os::unix::io::AsRawFd::as_raw_fd(&file), off, size);
            // A temp file is ours to delete, but only one the protocol marks.
            if t == b't' && path.contains("tty-graphics-protocol") {
                let _ = std::fs::remove_file(&path);
            }
            m?
        }
        _ => return None,
    };
    match k.num(b'f') {
        100 => {
            let img = image::load_from_memory(data.bytes()).ok()?.into_rgba8();
            let (w, h) = img.dimensions();
            Some(Image { w, h, bpp: 4, data: Store::Owned(img.into_raw()) })
        }
        f => {
            let bpp = if f == 24 { 3 } else { 4 };
            let (w, h) = (k.num(b's'), k.num(b'v'));
            let need = (w as usize).checked_mul(h as usize)?.checked_mul(bpp as usize)?;
            if w == 0 || h == 0 || data.bytes().len() < need {
                return None;
            }
            // View exactly the pixels (shm objects may be page-rounded).
            let mut data = data;
            data.narrow(need);
            Some(Image { w, h, bpp, data })
        }
    }
}

fn base64(s: &[u8]) -> Option<Vec<u8>> {
    let val = |c: u8| -> Option<u32> {
        Some(match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        } as u32)
    };
    let s: Vec<u8> = s.iter().copied().filter(|c| !c.is_ascii_whitespace() && *c != b'=').collect();
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    for c in s.chunks(4) {
        let mut n = 0u32;
        for (i, &b) in c.iter().enumerate() {
            n |= val(b)? << (18 - 6 * i);
        }
        let bytes = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&bytes[..c.len().saturating_sub(1)]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn b64(s: &[u8]) -> String {
        const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        s.chunks(3)
            .flat_map(|c| {
                let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
                (0..4).map(move |i| if i <= c.len() { T[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' })
            })
            .collect()
    }

    #[test]
    fn base64_roundtrip() {
        for s in [&b"M"[..], b"Ma", b"Man", b"hello world"] {
            assert_eq!(base64(b64(s).as_bytes()).unwrap(), s);
        }
    }

    #[test]
    fn inline_transmit_and_display_chunked() {
        let mut k = Kitty::default();
        let px = b64(&[255u8; 2 * 2 * 3]);
        let (a, b) = px.split_at(4);
        assert!(k.command(format!("Ga=T,f=24,s=2,v=2,m=1;{a}").as_bytes(), (1, 1), (5, 10)).is_empty());
        let d = k.command(format!("Gm=0;{b}").as_bytes(), (1, 1), (5, 10));
        assert_eq!(d, vec![(5, 10, 2, 2)]);
        assert_eq!(k.placements.len(), 1);
    }

    #[test]
    fn shm_is_mapped_and_unlinked() {
        let name = format!("/cz-kitty-test-{}", std::process::id());
        let c = CString::new(name.clone()).unwrap();
        unsafe {
            let fd = libc::shm_open(c.as_ptr(), libc::O_CREAT | libc::O_RDWR, 0o600);
            assert!(fd >= 0);
            assert_eq!(libc::ftruncate(fd, 12), 0);
            let p = libc::mmap(std::ptr::null_mut(), 12, libc::PROT_WRITE, libc::MAP_SHARED, fd, 0);
            assert_ne!(p, libc::MAP_FAILED);
            std::ptr::write_bytes(p as *mut u8, 9, 12);
            libc::munmap(p, 12);
            libc::close(fd);
        }
        let mut k = Kitty::default();
        k.command(format!("Ga=t,t=s,f=24,s=2,v=2,i=7;{}", b64(name.as_bytes())).as_bytes(), (0, 0), (5, 10));
        assert_eq!(k.image(7).unwrap().data.bytes(), &[9u8; 12]);
        assert!(unsafe { libc::shm_open(c.as_ptr(), libc::O_RDONLY, 0) } < 0, "unlinked after reading");
        k.command(b"Ga=p,i=7,c=2,r=1", (3, 0), (5, 10));
        assert_eq!(k.placements[0].rect(), (15, 0, 10, 10), "scaled to 2x1 cells");
        k.command(b"Ga=d,d=I,i=7", (0, 0), (5, 10));
        assert!(k.placements.is_empty() && k.image(7).is_none());
    }

    #[test]
    fn video_frames_stay_one_deep() {
        let mut k = Kitty::default();
        let px = b64(&[0u8; 4 * 4 * 3]);
        for _ in 0..10 {
            k.command(format!("Ga=T,f=24,s=4,v=4,C=1;{px}").as_bytes(), (0, 0), (5, 10));
        }
        assert_eq!(k.placements.len(), 1);
        assert_eq!(k.images.len(), 1, "covered anonymous frames are freed");
    }
}
