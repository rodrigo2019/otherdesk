//! Opt-in TCP experiment. Independent source and reverse input clocks, real
//! protocol framing, no nodes, discovery, capture, viewer or input sink.
use super::transport::{distribution, report, tick};
use super::*;
use crate::identity::Identity;
use otherdesk_proto::{FrameRate, StreamProfile};
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::atomic::AtomicUsize;
use std::thread;

mod pipeline;

struct Endpoint {
    reader: Box<dyn Read + Send>,
    writer: Box<dyn Write + Send>,
}

fn sockets() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (server, peer) = listener.accept().unwrap();
    drop(listener);
    assert_eq!(peer, client.local_addr().unwrap());
    for socket in [&client, &server] {
        socket.set_nodelay(true).unwrap();
        socket.set_read_timeout(Some(WRITE_TIMEOUT)).unwrap();
        socket.set_write_timeout(Some(WRITE_TIMEOUT)).unwrap();
    }
    (server, client)
}

fn encrypted() -> (Channel, Channel) {
    let (server, client) = sockets();
    let home = tempfile::tempdir().unwrap();
    let id = |name: &str| Identity::load_or_create(&home.path().join(name), name.into()).unwrap();
    let (a, b) = (id("viewer"), id("host"));
    thread::scope(|scope| {
        let host = scope.spawn(move || secure::accept(server, &b).unwrap());
        let viewer = secure::connect(client, &a).unwrap();
        (host.join().unwrap(), viewer)
    })
}

fn channels(noise: bool) -> (Endpoint, Endpoint) {
    if noise {
        let (server, client) = encrypted();
        let secure = |c: Channel| Endpoint { reader: Box::new(c.reader), writer: Box::new(c.writer) };
        return (secure(server), secure(client));
    }
    // Test-only lower bound with the same protocol and socket options but
    // without the Noise record layer. There is no non-loopback address.
    let (server, client) = sockets();
    let plain = |s: TcpStream| Endpoint { reader: Box::new(s.try_clone().unwrap()), writer: Box::new(s) };
    (plain(server), plain(client))
}

// Never issue a burst of expired IDs after a scheduler or codec stall.
fn clock(start: Instant, hz: u32, seconds: u32) -> impl Iterator<Item = (u32, Instant)> {
    let mut next = 0;
    std::iter::from_fn(move || {
        if next >= seconds * hz {
            return None;
        }
        let deadline = start + tick(next, hz);
        thread::sleep(deadline.saturating_duration_since(Instant::now()));
        let now = Instant::now();
        let current = (now.duration_since(start).as_nanos() * u128::from(hz) / 1_000_000_000) as u32;
        let id = current.max(next);
        next = id + 1;
        (id < seconds * hz).then_some((id, now))
    })
}

// Scroll a generated test card, not the mouse. Stamp 24 monochrome blocks
// so a long run verifies the *decoded* frame sequence even with lossy video.
fn card(w: u32, h: u32) -> Frame {
    let mut frame = Frame::new(w, h);
    for (i, pixel) in frame.bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
        let (x, y) = (i as u32 % w, i as u32 / w);
        let ink = y % 24 < 13 && x % 9 < 6 && (x / 9 + y / 24 * 37) % 71 < 51;
        *pixel = if ink { [40, 24, 8, 255] } else { [248, 248, 248, 255] };
    }
    frame
}

fn picture(base: &Frame, frame: &mut Frame, id: u32, fps: u32) {
    let stride = frame.width as usize * 4;
    let offset = (id * 300 / fps % frame.height) as usize * stride;
    let (tail, head) = base.bgra.split_at(offset);
    frame.bgra[..head.len()].copy_from_slice(head);
    frame.bgra[head.len()..].copy_from_slice(tail);
    for row in frame.bgra.chunks_exact_mut(stride).take(16) {
        for bit in 0..24 {
            row[bit * 64..bit * 64 + 64].fill(if id & (1 << bit) == 0 { 0 } else { 255 });
        }
    }
}

fn marker(frame: &Frame) -> u32 {
    let row = 8 * frame.width as usize * 4;
    (0..24).fold(0, |id, bit| id | (u32::from(frame.bgra[row + bit * 64 + 32] > 127) << bit))
}

#[test]
fn marker_survives_a_long_run() {
    let base = card(384, 32);
    let mut frame = base.clone();
    for id in [0, 255, 256, 65_536, 120 * 1800 - 1] {
        picture(&base, &mut frame, id, 120);
        assert_eq!(marker(&frame), id);
    }
}

fn setting(name: &str, default: &str) -> String {
    std::env::var(format!("OTHERDESK_BENCH_{name}")).unwrap_or_else(|_| default.into())
}

fn deltas(begin: &[Instant], end: &[Instant]) -> String {
    assert_eq!(begin.len(), end.len());
    distribution(begin.iter().zip(end).map(|(a, b)| b.checked_duration_since(*a).unwrap()))
}

#[test]
#[ignore = "local TCP, optional Windows codecs; set OTHERDESK_BENCH_SECONDS=1800 for soak"]
fn transport_loopback() {
    let fps: u32 = setting("FPS", "60").parse().unwrap();
    let seconds: u32 = setting("SECONDS", "5").parse().unwrap();
    let cap: usize = setting("CREDITS", "2").parse().unwrap();
    let kib: usize = setting("KIB", "96").parse().unwrap();
    let (w, h) = match setting("HEIGHT", "1080").as_str() {
        "720" => (1280, 720),
        "1080" => (1920, 1080),
        "1440" => (2560, 1440),
        "2160" => (3840, 2160),
        _ => panic!("expected 720, 1080, 1440 or 2160"),
    };
    assert!(matches!(fps, 60 | 90 | 120) && (1..=1800).contains(&seconds));
    assert!((1..=usize::from(MOST_IN_FLIGHT)).contains(&cap) && (1..=1024).contains(&kib));
    let mode = setting("MODE", "strict");
    let noise = setting("NOISE", "1") != "0";
    let codec = setting("CODEC", if mode == "stream" { "h264" } else { "bytes" });
    assert!(mode == "strict" || (mode == "stream" && noise && codec == "h264"), "stream requires H.264 and Noise");
    let mut source = match codec.as_str() {
        "bytes" => None,
        "h264" | "lossless" => {
            let profile = match setting("PROFILE", "auto").as_str() {
                "auto" => StreamProfile::Automatic,
                "productivity" => StreamProfile::Productivity,
                "smooth" => StreamProfile::Smooth,
                "gaming" => StreamProfile::Gaming,
                _ => panic!("expected auto, productivity, smooth or gaming"),
            };
            let request = Request {
                most: (w, h),
                quality: if codec == "lossless" { StreamQuality::Lossless } else { StreamQuality::Max },
                in_flight: cap as u8,
                codecs: vec![if codec == "lossless" { VideoCodec::Lossless } else { VideoCodec::H264 }],
                match_screen: false,
                sound: Some(false),
                places: false,
                adaptive: Some(Adaptive::Detail),
                tuning: Some(StreamTuning {
                    profile,
                    fps: match fps {
                        60 => FrameRate::Fps60,
                        90 => FrameRate::Fps90,
                        _ => FrameRate::Fps120,
                    },
                    refresh_hz: Some(fps),
                    ..Default::default()
                }),
            };
            if mode == "stream" {
                return pipeline::run(request, fps, seconds);
            }
            let screens = otherdesk_platform::system_screens().unwrap();
            let mut policy = policy::Policy::new(&request, Some(fps));
            let encoder = policy.open(&*screens, w, h).unwrap();
            println!("{profile:?} initial_encoder={:?} fallback={:?}", encoder.engine(), policy.fallback);
            Some((encoder, card(w, h), Frame::new(w, h)))
        }
        _ => panic!("expected bytes, h264 or lossless"),
    };
    let format = source.as_ref().map(|(enc, _, _)| enc.format());
    let (mut host, mut viewer) = channels(noise);
    let (out, messages) = Outbox::channel();
    let acked = AtomicUsize::new(0);
    let start = Instant::now() + Duration::from_millis(100);
    println!(
        "loopback {} debug={} NODELAY noise={noise} {fps}Hz {seconds}s cap={cap} {codec} {} ms=p50/p95/p99/max",
        std::env::consts::ARCH,
        cfg!(debug_assertions),
        format.map_or_else(|| format!("{kib}KiB (no codec)"), |f| format!("{w}x{h} {f:?}"))
    );
    thread::scope(|scope| {
        // Reverse direction: real input/control outbox, no OS injector.
        let writer = scope.spawn(move || {
            let (mut ids, mut dequeued) = (vec![], vec![]);
            for msg in messages {
                if let Message::Input(InputEvent::MouseTo { x, y }) = msg {
                    dequeued.push(Instant::now());
                    ids.push(u32::from(x) | (u32::from(y) << 16));
                }
                write_message(&mut viewer.writer, &msg).unwrap();
            }
            write_message(&mut viewer.writer, &Message::Visible(false)).unwrap();
            (ids, dequeued)
        });
        let reverse = scope.spawn(|| {
            let (mut ids, mut input, mut acks) = (vec![], vec![], vec![]);
            loop {
                match read_message(&mut host.reader).unwrap() {
                    Message::Input(InputEvent::MouseTo { x, y }) => {
                        input.push(Instant::now());
                        ids.push(u32::from(x) | (u32::from(y) << 16));
                    }
                    Message::FrameDone { .. } => {
                        acks.push(Instant::now());
                        acked.fetch_add(1, Ordering::Relaxed);
                    }
                    Message::Visible(false) => break,
                    _ => panic!("unexpected control"),
                }
            }
            (ids, input, acks)
        });
        // Drop the guard on unwind: a codec failure must not leave the input
        // producer keeping a 30-minute test alive.
        let (guard, stop) = mpsc::channel::<()>();
        let events = out.clone();
        let input = scope.spawn(move || {
            let (mut ids, mut posted) = (vec![], vec![]);
            for (id, now) in clock(start, 125, seconds) {
                if matches!(stop.try_recv(), Err(mpsc::TryRecvError::Disconnected)) {
                    break;
                }
                events.send(Message::Input(InputEvent::MouseTo { x: id as u16, y: (id >> 16) as u16 })).unwrap();
                ids.push(id);
                posted.push(now);
            }
            (ids, posted)
        });
        let receiver = scope.spawn(move || {
            let mut decoder = format.map(|f| {
                let mut dec = otherdesk_platform::system_screens().unwrap().decoder(f).unwrap();
                dec.set_fps(fps);
                dec
            });
            let (mut ids, mut received, mut done) = (vec![], vec![], vec![]);
            loop {
                let update = read_update(&mut viewer.reader).unwrap();
                if matches!(update, ScreenUpdate::Idle) {
                    break;
                }
                let ScreenUpdate::Video { data, .. } = update else { panic!("unexpected update") };
                let arrived = Instant::now();
                let id = if let Some(dec) = &mut decoder {
                    marker(&dec.decode(&data, w, h).unwrap().expect("requires one decoded picture per packet"))
                } else {
                    u32::from_le_bytes(data[..4].try_into().unwrap())
                };
                let end = Instant::now();
                out.send(Message::FrameDone {
                    decode_us: (end - arrived).as_micros() as u32,
                    busy: false,
                    feedback: None,
                })
                .unwrap();
                ids.push(id);
                received.push(arrived);
                done.push(end);
            }
            if let Some(dec) = decoder {
                println!("decoder={:?} CPU output", dec.engine());
            }
            (ids, received, done)
        });

        // Fixed credit control isolates transport from adaptive policy. Never
        // discard an encoded reference. Bytes mode carries only a sequence ID
        // and padding; its Video header is for framing, not a codec claim.
        let (mut ids, mut generated, mut sent, mut writes) = (vec![], vec![], vec![], vec![]);
        let (mut blocked, mut bytes) = (0, 0);
        for (id, now) in clock(start, fps, seconds) {
            assert!(!receiver.is_finished() && !reverse.is_finished(), "loopback reader stopped early");
            if sent.len() - acked.load(Ordering::Relaxed) >= cap {
                blocked += 1;
                continue;
            }
            let key = sent.is_empty();
            let data = if let Some((enc, base, frame)) = &mut source {
                picture(base, frame, id, fps);
                let mut data = enc.encode(frame, key).unwrap();
                while data.is_empty() && now.elapsed() < Duration::from_secs(2) {
                    thread::yield_now();
                    data = enc.pending().unwrap();
                }
                assert!(!data.is_empty(), "requires one packet per picture");
                data
            } else {
                let mut data = vec![0; kib * 1024];
                data[..4].copy_from_slice(&id.to_le_bytes());
                data
            };
            bytes += data.len();
            ids.push(id);
            generated.push(now);
            sent.push(Instant::now());
            let update = ScreenUpdate::Video {
                width: w as u16,
                height: h as u16,
                keyframe: key,
                format: format.unwrap_or_default(),
                data,
            };
            write_update(&mut host.writer, &update).unwrap();
            writes.push(Instant::now());
        }
        write_update(&mut host.writer, &ScreenUpdate::Idle).unwrap();
        let (decoded, received, done) = receiver.join().unwrap();
        let (events, posted) = input.join().unwrap();
        drop(guard);
        let (forwarded, dequeued) = writer.join().unwrap();
        let (arrivals, input, acks) = reverse.join().unwrap();
        if let Some((encoder, _, _)) = source {
            println!("final_encoder={:?}", encoder.engine());
        }
        assert!(!ids.is_empty() && !events.is_empty());
        assert_eq!(ids, decoded, "missing, duplicate or reordered video");
        // Outbox can replace adjacent absolute moves before writing. Attribute
        // only that loss to coalescing and time the surviving IDs, not slots.
        assert_eq!(forwarded, arrivals, "missing, duplicate or reordered input on wire");
        assert_eq!(events.last(), arrivals.last());
        assert!(arrivals.windows(2).all(|w| w[0] < w[1]));
        let posted: Vec<_> = arrivals.iter().map(|id| posted[events.binary_search(id).unwrap()]).collect();
        println!(
            "input={}/{} coalesced={} outbox_ms={} input_to_read_ms={} ack_ms={}",
            input.len(),
            seconds * 125,
            events.len() - input.len(),
            deltas(&posted, &dequeued),
            deltas(&posted, &input),
            deltas(&sent, &acks)
        );
        println!(
            "blocked={blocked} source_late_ms={} prepare_ms={} write_ms={} send_to_read_ms={} decode_ms={} source_to_done_ms={}",
            distribution(ids.iter().zip(&generated).map(|(&id, &t)| t - (start + tick(id, fps)))),
            deltas(&generated, &sent),
            deltas(&sent, &writes),
            deltas(&sent, &received),
            deltas(&received, &done),
            deltas(&generated, &done)
        );
        report(start, seconds, fps, &done, bytes);
        // Keep the cold result above, including initial keyframe and decoder
        // startup. Trim by source ID, not by the number that made it through.
        if seconds >= 3 && format.is_some() {
            let first = ids.partition_point(|id| *id < fps);
            println!(
                "after_1s ids={}/{} prepare_ms={} send_to_read_ms={} decode_ms={} source_to_done_ms={} interval_ms={}",
                ids.len() - first,
                (seconds - 1) * fps,
                deltas(&generated[first..], &sent[first..]),
                deltas(&sent[first..], &received[first..]),
                deltas(&received[first..], &done[first..]),
                deltas(&generated[first..], &done[first..]),
                distribution(done[first..].windows(2).map(|w| w[1] - w[0]))
            );
        }
    });
}
