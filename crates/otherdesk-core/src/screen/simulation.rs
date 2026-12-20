//! Optional streaming experiments. Never take a screenshot or inject input.
//! `adaptive_link` uses real H.264 packets from a scrolling PNG, a symmetric
//! model link and instantaneous processing. The transport tests need no PNG.
use super::*;

mod transport;
mod wire;

fn edge_psnr(frame: &Frame, decoded: &Frame) -> f64 {
    assert_eq!((frame.width, frame.height), (decoded.width, decoded.height));
    let (mut error, mut count) = (0f64, 0usize);
    let width = frame.width as usize;
    let pixels = frame.bgra.as_chunks::<4>().0;
    for (i, (p, q)) in pixels.iter().zip(decoded.bgra.as_chunks::<4>().0).enumerate() {
        let right = if (i + 1) % width == 0 { None } else { pixels.get(i + 1) };
        if [right, pixels.get(i + width)].into_iter().flatten().any(|n| (0..3).any(|j| p[j].abs_diff(n[j]) > 48)) {
            for j in 0..3 {
                count += 1;
                error += f64::from(p[j].abs_diff(q[j])).powi(2);
            }
        }
    }
    10. * (255f64.powi(2) * count as f64 / error).log10()
}

#[test]
#[ignore = "requires OTHERDESK_BENCH_SCREEN (RGB or RGBA PNG) and Windows H.264"]
fn adaptive_link() {
    let bytes = std::fs::read(std::env::var_os("OTHERDESK_BENCH_SCREEN").expect("PNG required")).unwrap();
    let src = decode_png(&bytes, (4096, 4096), 128 * 1024 * 1024).unwrap();
    let (w, h) = (src.width, src.height);
    assert_eq!((w % 2, h % 2), (0, 0));
    let screens = otherdesk_platform::system_screens().unwrap();
    let options = video_for(StreamQuality::Max, &[VideoCodec::H264]).0[0];
    let fixed = std::env::var_os("OTHERDESK_BENCH_FIXED").is_some();
    let margin = if fixed { h as usize / 10 } else { 0 };
    let stride = w as usize * 4;
    for (mbps, rtt, seconds) in [(20, 30, 8), (100, 30, 5), (1000, 2, 2), (1000, 30, 2)] {
        for auto in [Adaptive::Off, Adaptive::Detail, Adaptive::Motion] {
            let mut enc = screens.encoder(w, h, &options).unwrap();
            let mut dec = screens.decoder(options.format).unwrap();
            let mut feed = |f: &Frame, key: bool, qp: u8| {
                enc.set_qp(qp);
                let mut data = enc.encode(f, key).unwrap();
                let start = Instant::now();
                while data.is_empty() && start.elapsed() < Duration::from_secs(2) {
                    std::thread::yield_now();
                    data = enc.pending().unwrap();
                }
                assert!(!data.is_empty());
                let decoded = dec.decode(&data, w, h).unwrap().expect("one frame per packet");
                (data.len(), decoded)
            };
            let mut decoded = feed(&src, true, 18).1;
            let mut previous = src.clone();
            let mut patches = 0;
            let mut after_scroll = false;
            let mut patch_time = Duration::ZERO;
            let mut flow = Flow::new(auto, 2, 60);
            let trip = Duration::from_millis(rtt);
            let start = Instant::now() + trip;
            flow.visible(true, start);
            let mut acks = VecDeque::new();
            let mut wire = start;
            let mut now = start;
            let mut delivery = vec![];
            let mut last = src.clone();
            let mut peak_qp = 18;
            let mut sum = 0;
            let mut moving = vec![];
            let mut next = start;
            while now + Duration::from_micros(1) < start + Duration::from_secs(seconds) {
                while acks.front().is_some_and(|t| *t <= now) {
                    flow.ack(acks.pop_front().unwrap(), Duration::ZERO, false);
                }
                if flow.waiting(now) {
                    now = (*acks.front().unwrap()).min(now + Duration::from_millis(2));
                    continue;
                }
                if now < next {
                    now = next;
                    continue;
                }
                let i = 1 + ((now - start).as_secs_f64() * 60. + 1e-4).floor() as usize;
                let y = (20 * (i / 4) + [0, 4, 9, 15][i % 4]) % (h as usize - 2 * margin);
                last.bgra.copy_from_slice(&src.bgra);
                last.bgra[margin * stride..(h as usize - margin) * stride].rotate_left(y * stride);
                let qp = flow.motion_qp().unwrap_or(18);
                peak_qp = peak_qp.max(qp);
                let at = Instant::now();
                let n;
                if auto != Adaptive::Off
                    && std::env::var_os("OTHERDESK_BENCH_VIDEO_ONLY").is_none()
                    && let Some((packet, _)) = scroll::encode(&previous, &last, after_scroll)
                {
                    after_scroll = true;
                    decoded = scroll::apply(&decoded, &packet).unwrap();
                    n = packet.len();
                    patches += 1;
                    patch_time += at.elapsed();
                } else {
                    after_scroll = false;
                    (n, decoded) = feed(&last, false, qp);
                }
                previous.bgra.copy_from_slice(&last.bgra);
                if delivery.len() % 10 == 0 {
                    moving.push(edge_psnr(&last, &decoded));
                }
                flow.sent(now, n, true, Duration::ZERO);
                wire = wire.max(now) + Duration::from_secs_f64(n as f64 * 8. / (mbps as f64 * 1e6));
                acks.push_back(wire + trip);
                delivery.push(wire + trip / 2 - now);
                sum += n;
                next = now + flow.period();
                now = next;
            }
            for t in acks {
                flow.ack(t, Duration::ZERO, false);
            }
            let mut sizes = vec![];
            if after_scroll {
                let mut row = 0;
                while row < h as usize {
                    let (part, next) = scroll::refine(&last, row).unwrap();
                    sizes.push(part.len());
                    decoded = scroll::apply(&decoded, &part).unwrap();
                    row = next;
                }
                assert!(last == decoded);
            } else {
                for remaining in (1..=flow.passes()).rev() {
                    let (n, frame) = feed(&last, false, flow.refine_qp(remaining).unwrap_or(4));
                    sizes.push(n);
                    decoded = frame;
                }
            }
            let sharp = edge_psnr(&last, &decoded);
            let biggest = sizes.iter().max().unwrap();
            let total = sizes.iter().sum::<usize>();
            let count = delivery.len();
            let mut tail = delivery[count / 2..].to_vec();
            let p95 = |values: &mut [Duration]| {
                values.sort_unstable();
                values[(values.len() * 95).div_ceil(100) - 1].as_secs_f64() * 1000.
            };
            println!(
                "{mbps} Mbps, RTT {rtt} ms, auto={auto:?}: offered {:.1} fps, {:.1} Mbps, link p95 {:.1} ms, last half {:.1} ms, max QP {peak_qp}, edges moving {:.2} dB, final {sharp:.2} dB, refinement bytes {total} largest {biggest}, patches {patches}/{count}, mean pair {:?}",
                count as f64 / seconds as f64,
                sum as f64 * 8. / 1e6 / seconds as f64,
                p95(&mut delivery),
                p95(&mut tail),
                moving.iter().sum::<f64>() / moving.len() as f64,
                patch_time / patches.max(1)
            );
        }
    }
}
