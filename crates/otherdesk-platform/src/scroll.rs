//! Vertical scrolling between two native-size pictures. A small sample
//! proposes a displacement. Every copied span must then match byte for
//! byte on the sender. Exposed rows, the caret and other changes travel
//! as literals. The receiver keeps the previous *decoded* picture, so
//! moving a span never adds another generation of compression.
//!
//! The video codec sees neither side of this operation. Its next delta
//! still refers to the last video packet, even after a long scroll.
use crate::Frame;

const BLOCK: usize = 64 * 4;
const RANGE: usize = 128;
const MAX_RAW: usize = 2 * 1024 * 1024;
const SAME: u8 = 0;
const MOVED: u8 = 1;
const LITERAL: u8 = 2;

pub fn supported(f: &Frame) -> bool {
    (256..=8192).contains(&f.width)
        && (128..=8192).contains(&f.height)
        && f.width * f.height <= 4096 * 2160
        && f.bgra.len() == f.width as usize * f.height as usize * 4
}

// Ignore unchanged samples and ambiguous patterns such as a blank row.
fn displacement(old: &Frame, new: &Frame) -> Option<i16> {
    let stride = old.width as usize * 4;
    let h = old.height as usize;
    let mut votes = [0u16; RANGE * 2 + 1];
    for y in (h / 8..h * 7 / 8).step_by(h / 32) {
        for i in 1..8 {
            let x = (stride - BLOCK) * i / 8;
            let at = y * stride + x;
            let slice = &new.bgra[at..at + BLOCK];
            if slice == &old.bgra[at..at + BLOCK] {
                continue;
            }
            let mut matches = (y.saturating_sub(RANGE)..(y + RANGE + 1).min(h)).filter(|row| {
                let p = row * stride + x;
                &old.bgra[p..p + BLOCK] == slice
            });
            if let Some(row) = matches.next()
                && matches.next().is_none()
            {
                votes[row + RANGE - y] += 1;
            }
        }
    }
    let (i, n) = votes.iter().enumerate().max_by_key(|(_, n)| *n)?;
    (*n >= 4).then_some(i as i16 - RANGE as i16)
}

// zstd payload: signed source row offset (big endian), followed in raster
// order by a tag for each horizontal span of up to 64 pixels and its
// BGRA bytes when literal. Return None early for unrelated motion.
/// The flag indicates whether any span moved. Small edits alone keep
/// the progress of an ongoing refresh.
pub fn encode(old: &Frame, new: &Frame, after_scroll: bool) -> Option<(Vec<u8>, bool)> {
    if !supported(old) || (old.width, old.height, old.bgra.len()) != (new.width, new.height, new.bgra.len()) {
        return None;
    }
    // Keep small edits after a scroll off the old (pre-scroll) video
    // reference. A zero displacement only uses unchanged and literal spans.
    let dy = displacement(old, new).or(after_scroll.then_some(0))?;
    let stride = old.width as usize * 4;
    let mut raw = Vec::with_capacity(old.bgra.len() / BLOCK + stride);
    raw.extend_from_slice(&dy.to_be_bytes());
    let mut moved = 0;
    let limit = MAX_RAW.min(new.bgra.len() / 6);
    for (y, row) in new.bgra.chunks_exact(stride).enumerate() {
        let other = y.checked_add_signed(dy.into()).filter(|&v| v < old.height as usize);
        for (i, pixels) in row.chunks(BLOCK).enumerate() {
            let at = |v: usize| {
                let p = v * stride + i * BLOCK;
                &old.bgra[p..p + pixels.len()]
            };
            if pixels == at(y) {
                raw.push(SAME);
            } else if other.is_some_and(|v| pixels == at(v)) {
                raw.push(MOVED);
                moved += pixels.len();
            } else {
                raw.push(LITERAL);
                raw.extend_from_slice(pixels);
            }
        }
        if raw.len() > limit {
            return None;
        }
    }
    if !after_scroll && moved < new.bgra.len() / 32 {
        return None;
    }
    let packet = zstd::bulk::compress(&raw, 1).ok()?;
    (packet.len() <= 128 * 1024).then_some((packet, moved > 0))
}

// A still screen following a scroll can be far from the last video
// reference. Instead of a large video refresh, replace it with exact
// rows in interruptible chunks. The sentinel is followed by the first
// row (u16 big endian) and one or more complete BGRA rows.
const ROWS: i16 = i16::MIN;

pub fn refine(frame: &Frame, first: usize) -> Option<(Vec<u8>, usize)> {
    if !supported(frame) || first >= frame.height as usize {
        return None;
    }
    let stride = frame.width as usize * 4;
    let mut rows = (512 * 1024 / stride).min(frame.height as usize - first);
    loop {
        let next = first + rows;
        let mut raw = Vec::with_capacity(rows * stride + 4);
        raw.extend_from_slice(&ROWS.to_be_bytes());
        raw.extend_from_slice(&(first as u16).to_be_bytes());
        raw.extend_from_slice(&frame.bgra[first * stride..next * stride]);
        let packet = zstd::bulk::compress(&raw, 1).ok()?;
        if packet.len() <= 48 * 1024 {
            return Some((packet, next));
        }
        if rows == 1 {
            return None;
        }
        rows /= 2;
    }
}

pub fn apply(old: &Frame, packet: &[u8]) -> Option<Frame> {
    if !supported(old) || packet.len() > 128 * 1024 {
        return None;
    }
    let raw = zstd::bulk::decompress(packet, MAX_RAW).ok()?;
    let (dy, mut rest) = raw.split_first_chunk::<2>()?;
    let dy = i16::from_be_bytes(*dy);
    if dy == ROWS {
        let (first, rows) = rest.split_first_chunk::<2>()?;
        let stride = old.width as usize * 4;
        let start = u16::from_be_bytes(*first) as usize * stride;
        if rows.is_empty() || !rows.len().is_multiple_of(stride) || start + rows.len() > old.bgra.len() {
            return None;
        }
        let mut result = old.clone();
        result.bgra[start..start + rows.len()].copy_from_slice(rows);
        return Some(result);
    }
    if dy.unsigned_abs() as usize > RANGE {
        return None;
    }
    let stride = old.width as usize * 4;
    let mut result = old.clone();
    for (y, row) in result.bgra.chunks_exact_mut(stride).enumerate() {
        for (i, pixels) in row.chunks_mut(BLOCK).enumerate() {
            let (&tag, tail) = rest.split_first()?;
            rest = tail;
            match tag {
                SAME => (),
                MOVED => {
                    let v = y.checked_add_signed(dy.into())?;
                    if v >= old.height as usize {
                        return None;
                    }
                    let p = v * stride + i * BLOCK;
                    pixels.copy_from_slice(&old.bgra[p..p + pixels.len()]);
                }
                LITERAL => {
                    let (data, tail) = rest.split_at_checked(pixels.len())?;
                    pixels.copy_from_slice(data);
                    rest = tail;
                }
                _ => return None,
            }
        }
    }
    rest.is_empty().then_some(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrolls_both_ways_around_fixed_chrome_and_changing_pixels() {
        let mut old = Frame::new(533, 400);
        let stride = old.width as usize * 4;
        for (i, row) in old.bgra.chunks_mut(stride).enumerate() {
            for pixel in row[64 * 4..].chunks_mut(4) {
                pixel.copy_from_slice(&(i as u32).to_le_bytes());
            }
        }
        for dy in [-9isize, 7] {
            let mut new = old.clone();
            new.bgra[30 * stride..380 * stride].rotate_left((350 + dy).rem_euclid(350) as usize * stride);
            new.bgra[60 * stride + 400] ^= 17;
            let (packet, moved) = encode(&old, &new, false).unwrap();
            assert!(moved);
            assert!(apply(&old, &packet).unwrap() == new);
            assert!(apply(&old, &packet[..packet.len() / 2]).is_none());
        }
        assert!(encode(&old, &old, false).is_none());
        assert!(encode(&old, &Frame::filled(533, 400, [2; 4]), false).is_none());
        let mut row = 0;
        let mut restored = Frame::new(old.width, old.height);
        while row < old.height as usize {
            let (part, next) = refine(&old, row).unwrap();
            assert!(next > row && part.len() <= 48 * 1024);
            restored = apply(&restored, &part).unwrap();
            row = next;
        }
        assert!(restored == old);
        restored.bgra[1000] ^= 1;
        let (edit, moved) = encode(&old, &restored, true).unwrap();
        assert!(!moved);
        assert!(apply(&old, &edit).unwrap() == restored);
        for raw in [vec![0, 0], vec![0, 1, 99], vec![255, 255, MOVED], vec![0, 1, LITERAL, 1]] {
            assert!(apply(&old, &zstd::bulk::compress(&raw, 1).unwrap()).is_none());
        }
    }
}
