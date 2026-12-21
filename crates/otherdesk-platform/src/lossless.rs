//! Pictures sent exactly as they are, for a network fast enough to carry
//! them: the picture is cut into squares, only the squares that changed are
//! sent, each row of a square as differences from the pixel to its left
//! (mostly zeros on text and flat backgrounds), compressed with zstd in as
//! many parts as there are threads, at both ends.
//!
//! The data of one picture:
//!
//! ```text
//! flags      1 byte, 1 = keyframe (every square is in it)
//! squares    2 bytes across, 2 bytes down (big-endian)
//! changed    a bit for each square, left to right then down, first in
//!            the high bit of the first byte
//! parts      1 byte, then each part's length (4 bytes, big-endian)
//! parts      the changed squares in order, split as evenly as can be
//!            between the parts, each square row by row in B, G, R
//! ```

use std::borrow::Cow;

use crate::screen::{Decoder, Encoder, Frame, VideoCodec, VideoFormat, resize, threads};
use crate::{PlatformError, Result};

/// The side of the squares the picture is cut into.
const SQUARE: usize = 64;
/// zstd's fastest level: compresses screens at hundreds of MB/s a thread.
const LEVEL: i32 = 1;
const KEYFRAME: u8 = 1;

fn bad(what: &str) -> PlatformError {
    PlatformError::Os(format!("lossless picture: {what}"))
}

/// How a `width` by `height` picture is cut into squares.
#[derive(Clone, Copy)]
struct Grid {
    width: usize,
    height: usize,
    across: usize,
    down: usize,
}

impl Grid {
    fn new(width: u32, height: u32) -> Self {
        let (width, height) = (width as usize, height as usize);
        Grid { width, height, across: width.div_ceil(SQUARE), down: height.div_ceil(SQUARE) }
    }

    fn count(&self) -> usize {
        self.across * self.down
    }

    /// Square `i`'s left, top, width and height.
    fn rect(&self, i: usize) -> (usize, usize, usize, usize) {
        let (x, y) = (i % self.across * SQUARE, i / self.across * SQUARE);
        (x, y, SQUARE.min(self.width - x), SQUARE.min(self.height - y))
    }

    fn bytes(&self, i: usize) -> usize {
        let (_, _, w, h) = self.rect(i);
        w * h * 3
    }

    /// The squares that differ between `a` and `b`, in order.
    fn changed(&self, a: &Frame, b: &Frame) -> Vec<usize> {
        let stride = self.width * 4;
        let rows = self.down.div_ceil(threads()).max(1);
        std::thread::scope(|scope| {
            let bands: Vec<_> = (0..self.down)
                .step_by(rows)
                .map(|first| {
                    scope.spawn(move || {
                        let mut found = Vec::new();
                        for sy in first..(first + rows).min(self.down) {
                            for sx in 0..self.across {
                                let i = sy * self.across + sx;
                                let (x, y, w, h) = self.rect(i);
                                if (y..y + h).any(|row| {
                                    let at = row * stride + x * 4;
                                    a.bgra[at..at + w * 4] != b.bgra[at..at + w * 4]
                                }) {
                                    found.push(i);
                                }
                            }
                        }
                        found
                    })
                })
                .collect();
            bands.into_iter().flat_map(|b| b.join().unwrap_or_default()).collect()
        })
    }
}

/// `changed` split into `parts` runs as even as can be.
fn runs(changed: &[usize], parts: usize) -> Vec<&[usize]> {
    let per = changed.len().div_ceil(parts.max(1)).max(1);
    changed.chunks(per).collect()
}

/// Sends pictures exactly, at `width` by `height` (shrunk by area first
/// when the screen is bigger).
pub struct LosslessEncoder {
    width: u32,
    height: u32,
    last: Option<Frame>,
}

impl LosslessEncoder {
    pub fn new(width: u32, height: u32) -> Self {
        LosslessEncoder { width, height, last: None }
    }
}

impl Encoder for LosslessEncoder {
    fn encode(&mut self, frame: &Frame, keyframe: bool) -> Result<Vec<u8>> {
        let picture = if (frame.width, frame.height) == (self.width, self.height) {
            Cow::Borrowed(frame)
        } else {
            Cow::Owned(resize(frame, self.width, self.height))
        };
        let grid = Grid::new(self.width, self.height);
        let (keyframe, changed) = match &self.last {
            Some(last) if !keyframe => (false, grid.changed(last, &picture)),
            _ => (true, (0..grid.count()).collect()),
        };
        if changed.is_empty() {
            return Ok(Vec::new());
        }
        let parts = runs(&changed, threads().min(255));
        let squeezed: Vec<std::io::Result<Vec<u8>>> = std::thread::scope(|scope| {
            let picture: &Frame = &picture;
            let handles: Vec<_> = parts
                .iter()
                .map(|run| {
                    scope.spawn(move || {
                        let mut raw = Vec::with_capacity(run.iter().map(|&i| grid.bytes(i)).sum());
                        for &i in *run {
                            let (x, y, w, h) = grid.rect(i);
                            for row in y..y + h {
                                let at = (row * grid.width + x) * 4;
                                let mut left = [0u8; 3];
                                for p in picture.bgra[at..at + w * 4].as_chunks::<4>().0 {
                                    raw.extend([
                                        p[0].wrapping_sub(left[0]),
                                        p[1].wrapping_sub(left[1]),
                                        p[2].wrapping_sub(left[2]),
                                    ]);
                                    left = [p[0], p[1], p[2]];
                                }
                            }
                        }
                        zstd::bulk::compress(&raw, LEVEL)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(std::io::Error::other("panicked")))).collect()
        });

        let mut out = vec![if keyframe { KEYFRAME } else { 0 }];
        out.extend((grid.across as u16).to_be_bytes());
        out.extend((grid.down as u16).to_be_bytes());
        let mut bits = vec![0u8; grid.count().div_ceil(8)];
        for &i in &changed {
            bits[i / 8] |= 0x80 >> (i % 8);
        }
        out.extend(bits);
        out.push(parts.len() as u8);
        let squeezed: Vec<Vec<u8>> =
            squeezed.into_iter().collect::<std::io::Result<_>>().map_err(|e| bad(&e.to_string()))?;
        for part in &squeezed {
            out.extend((part.len() as u32).to_be_bytes());
        }
        for part in squeezed {
            out.extend(part);
        }
        match &mut self.last {
            Some(last) if (last.width, last.height) == (picture.width, picture.height) => {
                last.bgra.copy_from_slice(&picture.bgra);
            }
            last => *last = Some(picture.into_owned()),
        }
        Ok(out)
    }

    fn format(&self) -> VideoFormat {
        VideoFormat { codec: VideoCodec::Lossless, full_chroma: true }
    }
}

/// Puts pictures from [`LosslessEncoder`] back together.
#[derive(Default)]
pub struct LosslessDecoder {
    frame: Option<Frame>,
}

impl LosslessDecoder {
    pub fn new() -> Self {
        Self::default()
    }
}

impl Decoder for LosslessDecoder {
    fn decode(&mut self, data: &[u8], width: u32, height: u32) -> Result<Option<Frame>> {
        if !Frame::plausible(width, height) {
            return Err(bad("no screen is that size"));
        }
        let grid = Grid::new(width, height);
        let take = |data: &mut &[u8], n: usize| -> Result<Vec<u8>> {
            let (head, rest) = data.split_at_checked(n).ok_or_else(|| bad("cut short"))?;
            *data = rest;
            Ok(head.to_vec())
        };
        let mut rest = data;
        let head = take(&mut rest, 5)?;
        let keyframe = head[0] & KEYFRAME != 0;
        if (usize::from(u16::from_be_bytes([head[1], head[2]])), usize::from(u16::from_be_bytes([head[3], head[4]])))
            != (grid.across, grid.down)
        {
            return Err(bad("squares don't match the size"));
        }
        let bits = take(&mut rest, grid.count().div_ceil(8))?;
        let changed: Vec<usize> = (0..grid.count()).filter(|&i| bits[i / 8] & (0x80 >> (i % 8)) != 0).collect();
        let parts = usize::from(take(&mut rest, 1)?[0]);
        let mut lens = Vec::with_capacity(parts);
        for _ in 0..parts {
            let l = take(&mut rest, 4)?;
            lens.push(u32::from_be_bytes([l[0], l[1], l[2], l[3]]) as usize);
        }
        let mut squeezed = Vec::with_capacity(parts);
        for len in lens {
            let (part, after) = rest.split_at_checked(len).ok_or_else(|| bad("cut short"))?;
            squeezed.push(part);
            rest = after;
        }
        let runs = runs(&changed, parts);
        if runs.len() != squeezed.len() {
            return Err(bad("parts don't match the squares"));
        }

        if keyframe && changed.len() != grid.count() {
            return Err(bad("a whole picture with squares missing"));
        }
        if keyframe && self.frame.as_ref().is_none_or(|f| (f.width, f.height) != (width, height)) {
            self.frame = Some(Frame::filled(width, height, [0, 0, 0, 255]));
        }
        let Some(frame) = self.frame.as_mut().filter(|f| (f.width, f.height) == (width, height)) else {
            return Err(bad("a change without the picture it changes"));
        };

        // Each part unpacked by a thread of its own, then copied in.
        let raws: Vec<Result<Vec<u8>>> = std::thread::scope(|scope| {
            let handles: Vec<_> = runs
                .iter()
                .zip(&squeezed)
                .map(|(run, part)| {
                    scope.spawn(move || {
                        let want: usize = run.iter().map(|&i| grid.bytes(i)).sum();
                        let raw = zstd::bulk::decompress(part, want).map_err(|e| bad(&e.to_string()))?;
                        if raw.len() != want {
                            return Err(bad("a part of the wrong size"));
                        }
                        Ok(raw)
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap_or_else(|_| Err(bad("panicked")))).collect()
        });
        let stride = grid.width * 4;
        for (run, raw) in runs.iter().zip(raws) {
            let raw = raw?;
            let mut at = 0;
            for &i in *run {
                let (x, y, w, h) = grid.rect(i);
                for row in y..y + h {
                    let start = row * stride + x * 4;
                    let mut left = [0u8; 3];
                    let src = raw[at..at + w * 3].as_chunks::<3>().0;
                    for (p, d) in frame.bgra[start..start + w * 4].as_chunks_mut::<4>().0.iter_mut().zip(src) {
                        left = [left[0].wrapping_add(d[0]), left[1].wrapping_add(d[1]), left[2].wrapping_add(d[2])];
                        *p = [left[0], left[1], left[2], 255];
                    }
                    at += w * 3;
                }
            }
        }
        Ok(Some(frame.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn noisy(width: u32, height: u32, seed: u32) -> Frame {
        let mut f = Frame::new(width, height);
        let mut x = seed.wrapping_mul(2_654_435_761).max(1);
        for p in f.bgra.as_chunks_mut::<4>().0 {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            *p = [x as u8, (x >> 8) as u8, (x >> 16) as u8, 255];
        }
        f
    }

    #[test]
    fn pictures_come_back_exactly() {
        // Not a whole number of squares either way.
        let (w, h) = (200, 130);
        let mut enc = LosslessEncoder::new(w, h);
        let mut dec = LosslessDecoder::new();
        let first = noisy(w, h, 1);
        let data = enc.encode(&first, false).unwrap();
        assert_eq!(dec.decode(&data, w, h).unwrap().unwrap(), first);

        // A change in one corner sends only that square.
        let mut second = first.clone();
        second.bgra[(129 * 200 + 199) * 4] ^= 0xFF;
        let data = enc.encode(&second, false).unwrap();
        assert!(data.len() < 2_000, "{} bytes for one square", data.len());
        assert_eq!(dec.decode(&data, w, h).unwrap().unwrap(), second);

        // Nothing changed, nothing sent.
        assert!(enc.encode(&second, false).unwrap().is_empty());
    }

    #[test]
    fn a_change_without_its_picture_is_refused() {
        let (w, h) = (64, 64);
        let mut enc = LosslessEncoder::new(w, h);
        let _ = enc.encode(&noisy(w, h, 1), true).unwrap();
        let change = enc.encode(&noisy(w, h, 2), false).unwrap();
        assert!(LosslessDecoder::new().decode(&change, w, h).is_err());
        assert!(LosslessDecoder::new().decode(&change[..3], w, h).is_err());
    }

    #[test]
    fn sizes_and_whole_pictures_are_checked_before_making_room() {
        // One that says nothing of the squares it should have.
        let empty = |across: u16, down: u16| {
            let mut data = vec![KEYFRAME];
            data.extend(across.to_be_bytes());
            data.extend(down.to_be_bytes());
            data.extend(vec![0; (usize::from(across) * usize::from(down)).div_ceil(8)]);
            data.push(0);
            data
        };
        assert!(LosslessDecoder::new().decode(&empty(2, 1), 128, 64).is_err());
        for (w, h) in [(65_535, 65_535), (65_535, 16), (0, 64), (64, 0)] {
            let grid = Grid::new(w, h);
            let mut dec = LosslessDecoder::new();
            assert!(dec.decode(&empty(grid.across as u16, grid.down as u16), w, h).is_err(), "{w}x{h}");
            assert!(dec.frame.is_none(), "{w}x{h}");
        }
    }

    #[test]
    fn a_bigger_screen_is_shrunk_first() {
        let mut enc = LosslessEncoder::new(100, 50);
        let mut dec = LosslessDecoder::new();
        let data = enc.encode(&Frame::filled(200, 100, [10, 20, 30, 255]), true).unwrap();
        let back = dec.decode(&data, 100, 50).unwrap().unwrap();
        assert_eq!(back, Frame::filled(100, 50, [10, 20, 30, 255]));
    }
}
