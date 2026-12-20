//! Measures what the screen loses on its way to the other computer, and
//! how long each step takes. Ignored by default; run in release:
//!
//! ```text
//! cargo test --release -p otherdesk-platform -- --ignored --nocapture video_quality
//! ```
//!
//! It uses this computer's screen, or the PNG in `OTHERDESK_BENCH_SCREEN`
//! (saved there the first time, so later runs compare the same picture).
//! `OTHERDESK_BENCH_OUT` names a folder for side-by-side crops.
//! Set `OTHERDESK_BENCH_SYNTHETIC` to skip desktop capture and PNG input.

use std::path::Path;
use std::time::{Duration, Instant};

use crate::screen::{Capture, Decoder, Encoder, Frame, video_size};

fn load_png(path: &Path) -> Option<Frame> {
    let mut decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).ok()?));
    // 8 bits per channel, palettes expanded.
    decoder.set_transformations(png::Transformations::EXPAND | png::Transformations::STRIP_16);
    let mut reader = decoder.read_info().ok()?;
    let mut buf = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut buf).ok()?;
    let step = info.color_type.samples();
    let mut f = Frame::new(info.width, info.height);
    for (o, i) in f.bgra.as_chunks_mut::<4>().0.iter_mut().zip(buf.chunks_exact(step)) {
        *o = match step {
            1 | 2 => [i[0], i[0], i[0], 255],
            _ => [i[2], i[1], i[0], 255],
        };
    }
    Some(f)
}

fn save_png(path: &Path, f: &Frame) {
    let file = std::io::BufWriter::new(std::fs::File::create(path).unwrap());
    let mut e = png::Encoder::new(file, f.width, f.height);
    e.set_color(png::ColorType::Rgba);
    let mut w = e.write_header().unwrap();
    let rgba: Vec<u8> = f.bgra.as_chunks::<4>().0.iter().flat_map(|p| [p[2], p[1], p[0], 255]).collect();
    w.write_image_data(&rgba).unwrap();
}

pub(crate) fn screen() -> Frame {
    if std::env::var_os("OTHERDESK_BENCH_SYNTHETIC").is_some() {
        let mut frame = Frame::new(1920, 1080);
        for (i, pixel) in frame.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % 1920, i / 1920);
            *pixel = if x % 96 < 2 || y % 36 < 2 {
                [32, 32, 32, 255]
            } else {
                [x as u8, y as u8, (x / 7 + y / 2) as u8, 255]
            };
        }
        return frame;
    }
    let path = std::env::var_os("OTHERDESK_BENCH_SCREEN").map(std::path::PathBuf::from);
    if let Some(f) = path.as_deref().and_then(load_png) {
        return f;
    }
    let mut capture = super::capture::DesktopCapture::new(None).unwrap();
    for _ in 0..3 {
        capture.next(Duration::from_millis(200)).unwrap();
    }
    let f = capture.frame().unwrap().clone();
    if let Some(p) = path {
        save_png(&p, &f);
    }
    f
}

/// The ideal smaller picture: each pixel the exact average of the area it
/// covers, in full color.
pub(crate) fn reference(src: &Frame, w: u32, h: u32) -> Vec<[f32; 3]> {
    let weights = |len: usize, out: usize| -> Vec<Vec<(usize, f64)>> {
        let scale = len as f64 / out as f64;
        (0..out)
            .map(|i| {
                let (a, b) = (i as f64 * scale, (i + 1) as f64 * scale);
                let mut v = Vec::new();
                let mut s = a.floor() as usize;
                while (s as f64) < b && s < len {
                    let cover = (b.min(s as f64 + 1.0) - a.max(s as f64)) / scale;
                    if cover > 0.0 {
                        v.push((s, cover));
                    }
                    s += 1;
                }
                v
            })
            .collect()
    };
    let (sw, sh) = (src.width as usize, src.height as usize);
    let (xs, ys) = (weights(sw, w as usize), weights(sh, h as usize));
    let mut rows = vec![[0f64; 3]; w as usize * sh];
    for y in 0..sh {
        for (x, ws) in xs.iter().enumerate() {
            let mut acc = [0f64; 3];
            for &(s, k) in ws {
                let p = &src.bgra[(y * sw + s) * 4..];
                for c in 0..3 {
                    acc[c] += f64::from(p[2 - c]) * k;
                }
            }
            rows[y * w as usize + x] = acc;
        }
    }
    let mut out = vec![[0f32; 3]; (w * h) as usize];
    for (y, ws) in ys.iter().enumerate() {
        for x in 0..w as usize {
            let mut acc = [0f64; 3];
            for &(s, k) in ws {
                for c in 0..3 {
                    acc[c] += rows[s * w as usize + x][c] * k;
                }
            }
            out[y * w as usize + x] = acc.map(|v| v as f32);
        }
    }
    out
}

/// PSNR of `got` against `want`, over all pixels and over the pixels at
/// sharp edges (text, mostly).
pub(crate) fn psnr(want: &[[f32; 3]], got: &Frame) -> (f64, f64) {
    let w = got.width as usize;
    let (mut all, mut n, mut edge, mut ne) = (0f64, 0usize, 0f64, 0usize);
    for (i, r) in want.iter().enumerate() {
        let p = &got.bgra[i * 4..i * 4 + 3];
        let e: f64 = (0..3).map(|c| (f64::from(r[c]) - f64::from(p[2 - c])).powi(2)).sum();
        all += e;
        n += 3;
        let right = if (i + 1) % w != 0 { want.get(i + 1) } else { None };
        let below = want.get(i + w);
        let sharp = [right, below].into_iter().flatten().any(|o| (0..3).any(|c| (o[c] - r[c]).abs() > 48.0));
        if sharp {
            edge += e;
            ne += 3;
        }
    }
    let db = |s: f64, n: usize| 10.0 * (255.0f64.powi(2) / (s / n.max(1) as f64).max(1e-9)).log10();
    (db(all, n), db(edge, ne))
}

pub(crate) fn as_frame(want: &[[f32; 3]], w: u32, h: u32) -> Frame {
    let mut f = Frame::new(w, h);
    for (o, r) in f.bgra.as_chunks_mut::<4>().0.iter_mut().zip(want) {
        *o = [r[2].round() as u8, r[1].round() as u8, r[0].round() as u8, 255];
    }
    f
}

/// The part of `f` at `x, y`, `w` by `h`, shown `zoom` times as big.
pub(crate) fn crop(f: &Frame, x: u32, y: u32, w: u32, h: u32, zoom: u32) -> Frame {
    let mut out = Frame::new(w * zoom, h * zoom);
    for oy in 0..h * zoom {
        for ox in 0..w * zoom {
            let s = (((y + oy / zoom) * f.width + x + ox / zoom) * 4) as usize;
            let d = ((oy * w * zoom + ox) * 4) as usize;
            out.bgra[d..d + 4].copy_from_slice(&f.bgra[s..s + 4]);
        }
    }
    out
}

/// Pictures stacked side by side, with a thin gap.
pub(crate) fn side_by_side(parts: &[Frame]) -> Frame {
    let h = parts.iter().map(|p| p.height).max().unwrap_or(0);
    let w = parts.iter().map(|p| p.width + 8).sum::<u32>();
    let mut out = Frame::filled(w, h, [40, 40, 40, 255]);
    let mut x0 = 0;
    for p in parts {
        for y in 0..p.height {
            let s = (y * p.width * 4) as usize;
            let d = ((y * w + x0) * 4) as usize;
            out.bgra[d..d + (p.width * 4) as usize].copy_from_slice(&p.bgra[s..s + (p.width * 4) as usize]);
        }
        x0 += p.width + 8;
    }
    out
}

/// The screen scrolled up by `rows`, wrapping around: text moving as it
/// does when reading.
pub(crate) fn scrolled(f: &Frame, rows: u32) -> Frame {
    let stride = f.width as usize * 4;
    let cut = (rows % f.height) as usize * stride;
    let mut out = f.clone();
    out.bgra[..f.bgra.len() - cut].copy_from_slice(&f.bgra[cut..]);
    out.bgra[f.bgra.len() - cut..].copy_from_slice(&f.bgra[..cut]);
    out
}

pub(crate) struct Run {
    pub name: String,
    pub key_bytes: usize,
    pub key_psnr: (f64, f64),
    pub still_bytes: usize,
    pub still_psnr: (f64, f64),
    pub moving_bytes: usize,
    pub moving_psnr: (f64, f64),
    pub encode: Duration,
    pub decode: Duration,
    pub shots: Vec<Frame>,
}

impl std::fmt::Display for Run {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:<28} key {:>4} KB {:5.1}/{:4.1} dB | still +{:>4} KB {:5.1}/{:4.1} dB | moving {:>4} KB/frame ({:>4} Mbit/s at 60) {:5.1}/{:4.1} dB | encode {:>5.1} ms, decode {:>5.1} ms",
            self.name,
            self.key_bytes / 1024,
            self.key_psnr.0,
            self.key_psnr.1,
            self.still_bytes / 1024,
            self.still_psnr.0,
            self.still_psnr.1,
            self.moving_bytes / 1024,
            self.moving_bytes * 8 * 60 / 1_000_000,
            self.moving_psnr.0,
            self.moving_psnr.1,
            self.encode.as_secs_f64() * 1000.0,
            self.decode.as_secs_f64() * 1000.0,
        )
    }
}

fn mid(v: &mut [Duration]) -> Duration {
    v.sort();
    v.get(v.len() / 2).copied().unwrap_or_default()
}

/// Encodes the screen as a keyframe, then again `refine` times still, then
/// `moving` frames of it scrolling, decoding each.
pub(crate) fn run(
    name: &str,
    screen: &Frame,
    (w, h): (u32, u32),
    refine: u32,
    moving: u32,
    enc: &mut dyn Encoder,
    dec: &mut dyn Decoder,
) -> Run {
    let want = reference(screen, w, h);
    let (mut encode, mut decode) = (vec![], vec![]);
    let step = |enc: &mut dyn Encoder,
                dec: &mut dyn Decoder,
                frame: &Frame,
                key: bool,
                encode: &mut Vec<Duration>,
                decode: &mut Vec<Duration>| {
        let t = Instant::now();
        let mut data = enc.encode(frame, key).unwrap();
        let until = Instant::now() + Duration::from_millis(100);
        while data.is_empty() && Instant::now() < until {
            data = enc.pending().unwrap();
        }
        encode.push(t.elapsed());
        let t = Instant::now();
        let got = if data.is_empty() { None } else { dec.decode(&data, w, h).unwrap() };
        decode.push(t.elapsed());
        (data.len(), got)
    };
    let (key_bytes, mut got) = step(enc, dec, screen, true, &mut encode, &mut decode);
    // Decoders that keep pictures back before showing them add a frame
    // of delay each.
    let mut late = 0;
    while got.is_none() && late < 8 {
        late += 1;
        got = step(enc, dec, screen, false, &mut encode, &mut decode).1;
    }
    if late > 0 {
        println!("{name}: the decoder shows pictures {late} late");
    }
    let mut last = got.expect("the keyframe decodes");
    let key_psnr = psnr(&want, &last);
    let mut shots = vec![as_frame(&want, w, h), last.clone()];
    let mut still_bytes = 0;
    enc.sharpen(true);
    for _ in 0..refine {
        let (n, got) = step(enc, dec, screen, false, &mut encode, &mut decode);
        still_bytes += n;
        if let Some(g) = got {
            last = g;
        }
    }
    let still_psnr = psnr(&want, &last);
    shots.push(last);
    let (mut moving_bytes, mut sum, mut count) = (0, (0.0, 0.0), 0);
    let (mut enc_moving, mut dec_moving) = (vec![], vec![]);
    enc.sharpen(false);
    for i in 1..=moving {
        // A few pixels a frame, as a wheel scrolls.
        let frame = scrolled(screen, i * 5);
        let (n, got) = step(enc, dec, &frame, false, &mut enc_moving, &mut dec_moving);
        moving_bytes += n;
        if let Some(g) = got
            && i % 5 == 0
        {
            let p = psnr(&reference(&frame, w, h), &g);
            sum = (sum.0 + p.0, sum.1 + p.1);
            count += 1;
            if i == moving {
                // Scrolled back to line up with the others.
                shots.push(scrolled(&g, h - (i * 5 * h / screen.height) % h));
            }
        }
    }
    encode.extend(enc_moving);
    decode.extend(dec_moving);
    let p95 = |times: &mut [Duration]| {
        times.sort_unstable();
        times[(times.len() * 95).div_ceil(100) - 1]
    };
    println!(
        "{name}: encode {:?} p95={:?}, decode {:?} p95={:?}, initial hold={late}",
        enc.engine(),
        p95(&mut encode),
        dec.engine(),
        p95(&mut decode)
    );
    Run {
        name: name.to_owned(),
        key_bytes,
        key_psnr,
        still_bytes,
        still_psnr,
        moving_bytes: moving_bytes / moving.max(1) as usize,
        moving_psnr: (sum.0 / f64::from(count.max(1)), sum.1 / f64::from(count.max(1))),
        encode: mid(&mut encode),
        decode: mid(&mut decode),
        shots,
    }
}

/// Saves crops of `run`'s pictures: ideal, keyframe, sharpened, moving.
pub(crate) fn save_shots(run: &Run, (x, y, w, h): (u32, u32, u32, u32), zoom: u32) {
    let Some(dir) = std::env::var_os("OTHERDESK_BENCH_OUT") else { return };
    let dir = Path::new(&dir);
    let _ = std::fs::create_dir_all(dir);
    let parts: Vec<Frame> = run.shots.iter().map(|f| crop(f, x, y, w, h, zoom)).collect();
    let file = run.name.replace(|c: char| !c.is_ascii_alphanumeric(), "_");
    save_png(&dir.join(format!("{file}.png")), &side_by_side(&parts));
}

/// The size a Full HD watcher gets, or `OTHERDESK_BENCH_WATCHER` (`WxH`).
pub(crate) fn watcher() -> (u32, u32) {
    std::env::var("OTHERDESK_BENCH_WATCHER")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((1920, 1080))
}

#[test]
#[ignore]
fn video_quality() {
    use crate::screen::{Rate, VideoCodec, VideoFormat, VideoOptions};
    let screen = screen();
    let (w, h) = video_size(screen.width, screen.height, Some(watcher()));
    println!("screen {}x{} sent as {w}x{h}", screen.width, screen.height);
    let want = reference(&screen, w, h);
    let mut nv12 = Vec::new();
    let t = Instant::now();
    crate::screen::bgra_to_nv12(&screen, w, h, &mut nv12);
    let took = t.elapsed();
    let back = crate::screen::nv12_to_bgra(&nv12, w as usize, h as usize, w, h);
    let p = psnr(&want, &back);
    println!("conversion alone, 4:2:0: {:.1}/{:.1} dB, {took:?}", p.0, p.1);
    let (mut main, mut aux) = (Vec::new(), Vec::new());
    let t = Instant::now();
    crate::screen::bgra_to_nv12_pair(&screen, w, h, &mut main, &mut aux);
    let took = t.elapsed();
    let t = Instant::now();
    let back = crate::screen::nv12_pair_to_bgra((&main, w as usize, h as usize), (&aux, w as usize, h as usize), w, h);
    let back_took = t.elapsed();
    let p = psnr(&want, &back);
    println!("conversion alone, 4:4:4: {:.1}/{:.1} dB, {took:?} (back {back_took:?})", p.0, p.1);

    let only = std::env::var("OTHERDESK_BENCH_ONLY").unwrap_or_default();
    let h264 = |full_chroma| VideoFormat { codec: VideoCodec::H264, full_chroma };
    let configs = [
        ("cbr-15", VideoOptions { format: h264(false), rate: Rate::Bitrate(w * h * 60 / 8), still_qp: 51 }),
        ("cbr-15+sharpen", VideoOptions { format: h264(false), rate: Rate::Bitrate(w * h * 60 / 8), still_qp: 14 }),
        ("420-qp22", VideoOptions { format: h264(false), rate: Rate::Quality { qp: 22 }, still_qp: 12 }),
        ("444-qp26", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 26 }, still_qp: 14 }),
        ("444-qp22", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 22 }, still_qp: 12 }),
        ("444-qp18", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 18 }, still_qp: 8 }),
        ("444-qp18-s4", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 18 }, still_qp: 4 }),
        ("444-qp24-s10", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 24 }, still_qp: 10 }),
        ("444-qp16-s6", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 16 }, still_qp: 6 }),
        ("444-qp30-s16", VideoOptions { format: h264(true), rate: Rate::Quality { qp: 30 }, still_qp: 16 }),
        ("420-qp28-s16", VideoOptions { format: h264(false), rate: Rate::Quality { qp: 28 }, still_qp: 16 }),
        (
            "hevc-cbr-6",
            VideoOptions {
                format: VideoFormat { codec: VideoCodec::Hevc, full_chroma: false },
                rate: Rate::Bitrate(6_000_000),
                still_qp: 20,
            },
        ),
        (
            "av1-cbr-6",
            VideoOptions {
                format: VideoFormat { codec: VideoCodec::Av1, full_chroma: false },
                rate: Rate::Bitrate(6_000_000),
                still_qp: 20,
            },
        ),
        ("h264-cbr-6", VideoOptions { format: h264(false), rate: Rate::Bitrate(6_000_000), still_qp: 20 }),
    ];
    for (name, options) in configs {
        if !only.is_empty() && !only.split(',').any(|o| o == name) {
            continue;
        }
        let made = super::codec::MfVideoEncoder::new(w, h, &options)
            .and_then(|e| Ok((e, super::codec::MfVideoDecoder::new(options.format)?)));
        let (mut enc, mut dec) = match made {
            Ok(m) => m,
            Err(e) => {
                println!("{name}: {e}");
                continue;
            }
        };
        let r = run(name, &screen, (w, h), 3, 60, &mut enc, &mut dec);
        println!("{r}");
        save_shots(&r, (w / 2 - 200, h / 3, 400, 220), 2);
    }
}

/// A smaller screen watched on a bigger one, step by step, so each loss can
/// be seen on its own: the picture in `OTHERDESK_SIM_IN` (say a Full HD
/// screenshot) only enlarged, only compressed, and both, saved as PNGs in
/// `OTHERDESK_SIM_OUT` at the size the watcher (`OTHERDESK_BENCH_WATCHER`,
/// default 2880x1800) shows them. Run with `cargo test --release -p
/// otherdesk-platform --lib -- --ignored --nocapture simulate_watching`.
#[test]
#[ignore]
fn simulate_watching() {
    use crate::screen::{Rate, VideoCodec, VideoFormat, VideoOptions, enlarge_to_fit, resize_with};
    let (Some(input), Some(out)) = (std::env::var_os("OTHERDESK_SIM_IN"), std::env::var_os("OTHERDESK_SIM_OUT")) else {
        println!("set OTHERDESK_SIM_IN and OTHERDESK_SIM_OUT");
        return;
    };
    let out = Path::new(&out);
    std::fs::create_dir_all(out).unwrap();
    let screen = load_png(Path::new(&input)).expect("a PNG");
    let watcher = std::env::var("OTHERDESK_BENCH_WATCHER")
        .ok()
        .and_then(|s| {
            let (a, b) = s.split_once('x')?;
            Some((a.parse().ok()?, b.parse().ok()?))
        })
        .unwrap_or((2880, 1800));
    let (w, h) = video_size(screen.width, screen.height, Some(watcher));
    let shown = enlarge_to_fit(screen.clone(), watcher);
    println!("{}x{} sent as {w}x{h}, shown as {}x{}", screen.width, screen.height, shown.width, shown.height);
    let bilinear = |t: f64| (1.0 - t.abs()).max(0.0);
    let save = |name: &str, f: &Frame| save_png(&out.join(format!("{name}.png")), f);
    save("A-original", &screen);
    save("B-only-enlarged-bilinear-old", &resize_with(&screen, shown.width, shown.height, 1, bilinear));
    save("C-only-enlarged-catmull-rom-now", &shown);

    let want = reference(&screen, w, h);
    let h264 = VideoFormat { codec: VideoCodec::H264, full_chroma: true };
    for (name, qp, still_qp) in [("best", 18, 4), ("balanced", 24, 10), ("saver", 30, 16)] {
        let options = VideoOptions { format: h264, rate: Rate::Quality { qp }, still_qp };
        let mut enc = super::codec::MfVideoEncoder::new(w, h, &options).unwrap();
        let mut dec = super::codec::MfVideoDecoder::new(h264).unwrap();
        let r = run(name, &screen, (w, h), 3, 60, &mut enc, &mut dec);
        println!("{r}");
        // Shots: ideal, keyframe, still (sharpened), scrolling.
        for (shot, when) in [(&r.shots[2], "still"), (&r.shots[3], "scrolling")] {
            let p = psnr(&want, shot);
            println!("  {name} {when}: {:.1}/{:.1} dB against the original", p.0, p.1);
            save(&format!("D-{name}-{when}-only-compressed"), shot);
            save(&format!("E-{name}-{when}-compressed-and-enlarged"), &enlarge_to_fit(shot.clone(), watcher));
        }
    }
}

/// How sharp a picture sent smaller than the screen showing it comes out
/// once made bigger, by filter; and what sending pictures exactly costs.
/// Run with `cargo test --release -p otherdesk-platform --lib -- --ignored
/// --nocapture lossless_and_enlarging`.
#[test]
#[ignore]
fn lossless_and_enlarging() {
    use crate::screen::{catmull_rom, resize, resize_with};
    let screen = screen();
    let (big_w, big_h) = (screen.width, screen.height);
    // The same screen as a computer with fewer pixels would show it.
    let (w, h) = ((big_w * 2 / 3) & !1, (big_h * 2 / 3) & !1);
    let small = resize(&screen, w, h);
    let want = reference(&screen, big_w, big_h);
    let bilinear = |t: f64| (1.0 - t.abs()).max(0.0);
    let lanczos3 = |t: f64| {
        let t = t.abs();
        if t < 1e-9 {
            1.0
        } else if t < 3.0 {
            let pt = std::f64::consts::PI * t;
            3.0 * pt.sin() * (pt / 3.0).sin() / (pt * pt)
        } else {
            0.0
        }
    };
    type Kernel = fn(f64) -> f64;
    let filters: [(&str, usize, Kernel); 3] =
        [("bilinear (Windows)", 1, bilinear), ("catmull-rom", 2, catmull_rom), ("lanczos-3", 3, lanczos3)];
    let mut shots = vec![crop(&screen, big_w / 2 - 300, big_h / 3, 600, 330, 1)];
    for (name, support, kernel) in filters {
        let t = Instant::now();
        let up = resize_with(&small, big_w, big_h, support, kernel);
        let took = t.elapsed();
        let p = psnr(&want, &up);
        println!("{w}x{h} made {big_w}x{big_h} with {name:<20} {:.1}/{:.1} dB, {took:?}", p.0, p.1);
        shots.push(crop(&up, big_w / 2 - 300, big_h / 3, 600, 330, 1));
    }
    if let Some(dir) = std::env::var_os("OTHERDESK_BENCH_OUT") {
        save_png(&Path::new(&dir).join("enlarging.png"), &side_by_side(&shots));
    }

    // Sending the smaller one exactly: a keyframe, then a scroll.
    let mut enc = crate::LosslessEncoder::new(w, h);
    let mut dec = crate::LosslessDecoder::new();
    let t = Instant::now();
    let key = enc.encode(&small, true).unwrap();
    let key_took = t.elapsed();
    let t = Instant::now();
    assert_eq!(dec.decode(&key, w, h).unwrap().unwrap(), small);
    println!(
        "lossless {w}x{h}: keyframe {} KB ({:.1}x smaller), encode {key_took:?}, decode {:?}",
        key.len() / 1024,
        (w * h * 4) as f64 / key.len() as f64,
        t.elapsed()
    );
    let (mut bytes, mut enc_t, mut dec_t) = (0, Vec::new(), Vec::new());
    let frames = 60;
    for i in 1..=frames {
        let f = scrolled(&small, i * 5);
        let t = Instant::now();
        let data = enc.encode(&f, false).unwrap();
        enc_t.push(t.elapsed());
        let t = Instant::now();
        let back = dec.decode(&data, w, h).unwrap().unwrap();
        dec_t.push(t.elapsed());
        assert!(back == f, "came back different");
        bytes += data.len();
    }
    let per = bytes / frames as usize;
    println!(
        "lossless scrolling: {} KB/frame ({} Mbit/s at 60), encode {:?}, decode {:?}",
        per / 1024,
        per * 8 * 60 / 1_000_000,
        mid(&mut enc_t),
        mid(&mut dec_t)
    );
    // Typing: a word's worth of pixels changes.
    let mut typed = small.clone();
    for y in 300..316 {
        for x in 400..460 {
            typed.bgra[(y * w as usize + x) * 4] ^= 0x40;
        }
    }
    let _ = enc.encode(&small, true).unwrap();
    let data = enc.encode(&typed, false).unwrap();
    println!("lossless typing a word: {} bytes", data.len());
}
