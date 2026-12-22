//! Small pictures of every monitor, for the watcher to pick one.

use super::*;

/// Takes thumbnails of every monitor while the watcher asks for them,
/// readying the ones that changed for [`stream`] to send, until the
/// stream ends.
pub(super) fn take_thumbnails(screens: &dyn Screens, from: &FromWatcher) {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut sent: Vec<u64> = Vec::new();
    let mut size_sent = None;
    while !from.done.load(Ordering::SeqCst) {
        let Some(size) = *from.thumbnails.lock().unwrap_or_else(|e| e.into_inner()) else {
            // Asked again later: send them all then.
            sent.clear();
            std::thread::sleep(Duration::from_millis(50));
            continue;
        };
        if size_sent != Some(size) {
            sent.clear();
            size_sent = Some(size);
        }
        let started = Instant::now();
        let frames = screens.thumbnails(size).unwrap_or_default();
        sent.resize(frames.len(), 0);
        let mut ready = Vec::new();
        for (i, frame) in frames.iter().enumerate().take(usize::from(u8::MAX)) {
            let mut hasher = DefaultHasher::new();
            frame.bgra.hash(&mut hasher);
            (frame.width, frame.height).hash(&mut hasher);
            let hash = hasher.finish() | 1;
            if sent[i] == hash {
                continue;
            }
            if let Some(png) = encode_thumbnail(frame) {
                sent[i] = hash;
                ready.push((i as u8, png));
            }
        }
        if !ready.is_empty() {
            let mut queue = from.thumbnails_ready.lock().unwrap_or_else(|e| e.into_inner());
            // Newer ones replace any not sent yet.
            queue.retain(|(m, _)| !ready.iter().any(|(r, _)| r == m));
            queue.extend(ready);
        }
        while started.elapsed() < THUMBNAIL_EVERY && !from.done.load(Ordering::SeqCst) {
            let now = *from.thumbnails.lock().unwrap_or_else(|e| e.into_inner());
            if now != Some(size) {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

/// A thumbnail as a PNG file (RGB, quick to make: thumbnails go often).
pub(super) fn encode_thumbnail(frame: &Frame) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let rgb: Vec<u8> = frame.bgra.as_chunks::<4>().0.iter().flat_map(|&[b, g, r, _]| [r, g, b]).collect();
    let mut writer = encoder.write_header().ok()?;
    writer.write_image_data(&rgb).ok()?;
    writer.finish().ok()?;
    Some(out)
}

/// A thumbnail sent by [`encode_thumbnail`], no bigger than any asked for.
pub(super) fn decode_thumbnail(bytes: &[u8]) -> Option<Frame> {
    let most = THUMBNAIL_MOST.0 as usize * THUMBNAIL_MOST.1 as usize * 4;
    decode_png(bytes, THUMBNAIL_MOST, most)
}

pub(super) fn decode_png(bytes: &[u8], limit: (u32, u32), most: usize) -> Option<Frame> {
    let mut decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), png::Limits { bytes: most });
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    if reader.info().width > limit.0 || reader.info().height > limit.1 {
        return None;
    }
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let (w, h) = (info.width, info.height);
    let pixels = &buf[..info.buffer_size()];
    let bgra: Vec<u8> = match info.color_type {
        png::ColorType::Rgb => pixels.as_chunks::<3>().0.iter().flat_map(|&[r, g, b]| [b, g, r, 255]).collect(),
        png::ColorType::Rgba => pixels.as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [b, g, r, 255]).collect(),
        _ => return None,
    };
    Some(Frame { width: w, height: h, bgra })
}
