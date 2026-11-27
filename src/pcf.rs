//! Minimal dependency-free PCF reader. Bitmaps are normalised to MSB-first rows at load time.
//! PCF holds 16-bit codes only (no code points above U+FFFF).

use std::fs;

struct Rd<'a> {
    d: &'a [u8],
    p: usize,
    msb: bool,
}

impl<'a> Rd<'a> {
    fn new(d: &'a [u8], p: usize, msb: bool) -> Self {
        Rd { d, p, msb }
    }
    fn take<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let s = self.d.get(self.p..self.p + N).ok_or_else(|| "pcf: unexpected eof".to_string())?;
        self.p += N;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take::<1>()?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        let a = self.take::<2>()?;
        Ok(if self.msb { u16::from_be_bytes(a) } else { u16::from_le_bytes(a) })
    }
    fn i16(&mut self) -> Result<i16, String> {
        Ok(self.u16()? as i16)
    }
    fn u32(&mut self) -> Result<u32, String> {
        let a = self.take::<4>()?;
        Ok(if self.msb { u32::from_be_bytes(a) } else { u32::from_le_bytes(a) })
    }
    fn i32(&mut self) -> Result<i32, String> {
        Ok(self.u32()? as i32)
    }
}

#[derive(Clone, Copy)]
struct Metric {
    lsb: i16,
    rsb: i16,
    width: i16,
    ascent: i16,
    descent: i16,
}

pub struct Glyph<'a> {
    pub w: i32,
    pub h: i32,
    pub left: i32,
    pub ascent: i32,
    pub adv: i32,
    rows: &'a [u8],
    stride: usize,
}

impl<'a> Glyph<'a> {
    #[inline]
    pub fn get(&self, r: usize, c: usize) -> bool {
        self.rows.get(r * self.stride + c / 8).map_or(false, |b| (b >> (7 - (c % 8))) & 1 != 0)
    }
}

pub struct Font {
    enc: Vec<u16>,
    min1: u16,
    max1: u16,
    min2: u16,
    max2: u16,
    default_char: u32,
    metrics: Vec<Metric>,
    offs: Vec<u32>,
    bits: Vec<u8>,
    pad: usize,
    pub ascent: i32,
    pub descent: i32,
}

impl Font {
    pub fn load(path: &str) -> Result<Font, String> {
        let d = fs::read(path).map_err(|e| format!("{}: {}", path, e))?;
        Font::parse(&d)
    }

    pub fn parse(d: &[u8]) -> Result<Font, String> {
        if d.len() < 8 || d[..4] != [1, b'f', b'c', b'p'] {
            return Err("pcf: bad magic".into());
        }
        let mut h = Rd::new(d, 4, false);
        let n = h.u32()? as usize;
        let mut tabs: Vec<(u32, u32, u32)> = Vec::new();
        for _ in 0..n {
            let ty = h.u32()?;
            let fmt = h.u32()?;
            let _size = h.u32()?;
            let off = h.u32()?;
            tabs.push((ty, fmt, off));
        }
        let find = |ty: u32| tabs.iter().find(|t| t.0 == ty).copied();

        let (_, fmt, off) = find(4).ok_or("pcf: no metrics table")?;
        let mut r = Rd::new(d, off as usize + 4, fmt & 4 != 0);
        let compressed = fmt & 0x100 != 0;
        let count = if compressed { r.u16()? as usize } else { r.u32()? as usize };
        let mut metrics = Vec::with_capacity(count);
        for _ in 0..count {
            let m = if compressed {
                let b = |v: u8| v as i16 - 0x80;
                Metric { lsb: b(r.u8()?), rsb: b(r.u8()?), width: b(r.u8()?), ascent: b(r.u8()?), descent: b(r.u8()?) }
            } else {
                let m = Metric { lsb: r.i16()?, rsb: r.i16()?, width: r.i16()?, ascent: r.i16()?, descent: r.i16()? };
                let _attr = r.u16()?;
                m
            };
            metrics.push(m);
        }

        let (_, bfmt, off) = find(8).ok_or("pcf: no bitmap table")?;
        let msb_byte = bfmt & 4 != 0;
        let msb_bit = bfmt & 8 != 0;
        let mut r = Rd::new(d, off as usize + 4, msb_byte);
        let gcount = r.u32()? as usize;
        if gcount != metrics.len() {
            return Err("pcf: metrics/bitmap count mismatch".into());
        }
        let mut offs = Vec::with_capacity(gcount);
        for _ in 0..gcount {
            offs.push(r.u32()?);
        }
        let mut sizes = [0u32; 4];
        for s in sizes.iter_mut() {
            *s = r.u32()?;
        }
        let pad = 1usize << (bfmt & 3);
        let su = 1usize << ((bfmt >> 4) & 3);
        let size = sizes[(bfmt & 3) as usize] as usize;
        let mut bits = d.get(r.p..r.p + size).ok_or("pcf: bitmap data out of range")?.to_vec();
        if msb_bit != msb_byte && su > 1 {
            for c in bits.chunks_exact_mut(su) {
                c.reverse();
            }
        }
        if !msb_bit {
            for b in bits.iter_mut() {
                *b = b.reverse_bits();
            }
        }

        let (_, efmt, off) = find(32).ok_or("pcf: no encoding table")?;
        let mut r = Rd::new(d, off as usize + 4, efmt & 4 != 0);
        let min2 = r.i16()?.max(0) as u16;
        let max2 = r.i16()?.max(0) as u16;
        let min1 = r.i16()?.max(0) as u16;
        let max1 = r.i16()?.max(0) as u16;
        let default_char = r.i16()?.max(0) as u32;
        if max2 < min2 || max1 < min1 {
            return Err("pcf: bad encoding range".into());
        }
        let cnt = (max2 - min2 + 1) as usize * (max1 - min1 + 1) as usize;
        let mut enc = Vec::with_capacity(cnt);
        for _ in 0..cnt {
            enc.push(r.u16()?);
        }

        let (ascent, descent) = match find(256).or_else(|| find(2)) {
            Some((_, afmt, off)) => {
                let mut r = Rd::new(d, off as usize + 12, afmt & 4 != 0);
                (r.i32()?, r.i32()?)
            }
            None => (
                metrics.iter().map(|m| m.ascent as i32).max().unwrap_or(8),
                metrics.iter().map(|m| m.descent as i32).max().unwrap_or(2),
            ),
        };
        Ok(Font { enc, min1, max1, min2, max2, default_char, metrics, offs, bits, pad, ascent, descent })
    }

    pub fn glyph_count(&self) -> usize {
        self.metrics.len()
    }

    pub fn glyph(&self, code: u32) -> Option<Glyph<'_>> {
        if code > 0xffff {
            return None;
        }
        let (b1, b2) = ((code >> 8) as u16, (code & 0xff) as u16);
        if b1 < self.min1 || b1 > self.max1 || b2 < self.min2 || b2 > self.max2 {
            return None;
        }
        let i = (b1 - self.min1) as usize * (self.max2 - self.min2 + 1) as usize + (b2 - self.min2) as usize;
        let gi = *self.enc.get(i)?;
        if gi == 0xffff {
            return None;
        }
        let m = *self.metrics.get(gi as usize)?;
        let w = (m.rsb as i32 - m.lsb as i32).max(0);
        let h = (m.ascent as i32 + m.descent as i32).max(0);
        let pb = self.pad;
        let stride = ((w as usize + 8 * pb - 1) / (8 * pb)) * pb;
        let o = *self.offs.get(gi as usize)? as usize;
        let rows = self.bits.get(o..o + stride * h as usize)?;
        Some(Glyph { w, h, left: m.lsb as i32, ascent: m.ascent as i32, adv: m.width as i32, rows, stride })
    }

    pub fn default_glyph(&self) -> Option<Glyph<'_>> {
        self.glyph(self.default_char)
    }
}
