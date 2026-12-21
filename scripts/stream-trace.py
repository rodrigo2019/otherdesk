"""Reads a stream trace (OTHERDESK_STREAM_TRACE, see docs/DEVELOPMENT.md).

    python scripts/stream-trace.py trace.txt [ms after each start, 600]

For each mouse button pressed (or, in a trace without input, each time
pictures grow after small ones), the pictures of the time after it: when
each came, how much later than the one before, its size, and how long
after coming it was decoded and drawn. A picture that comes late was late
on the other computer or the network; one that comes on time and is drawn
late was late here.
"""

import re
import sys


def parse(path):
    pics, inputs, reports, fps = {}, [], [], None
    for line in open(path, encoding="utf-8", errors="replace"):
        head, _, rest = line.strip().partition(" ")
        try:
            t = float(head)
        except ValueError:
            continue
        what, _, rest = rest.partition(" ")
        fields = dict(f.split("=", 1) for f in rest.split() if "=" in f)
        if what == "stream":
            m = re.search(r"fps: Fps(\d+)", rest)
            fps = int(m.group(1)) if m else None
            # A new stream numbers its pictures from 0 again.
            pics = {k: v for k, v in pics.items() if False}
            inputs, reports = [], []
        elif what == "pic":
            pics[int(fields["n"])] = {
                "t": t,
                "kind": fields["kind"],
                "bytes": int(fields["bytes"]),
                "read": float(fields["read"]),
                "call": float(fields["call"]),
            }
        elif what in ("decoded", "drawn") and int(fields["n"]) in pics:
            pics[int(fields["n"])][what] = float(fields["after"])
        elif what == "input" and fields.get("pressed") == "true":
            inputs.append((t, rest.split()[0]))
        elif what == "report":
            reports.append((t, rest))
    return [pics[n] for n in sorted(pics)], inputs, reports, fps


def starts(pics, inputs):
    """(time, what, ms of stillness before it)"""
    if inputs:
        out, last = [], None
        for t, what in inputs:
            # One start for a burst of presses.
            if last is None or t - last > 1000:
                out.append((t, what, None if last is None else t - last))
            last = t
        return out
    out, last_big = [], None
    for i, p in enumerate(pics):
        if p["bytes"] >= 20_000:
            if last_big is not None and p["t"] - last_big > 500:
                out.append((p["t"] - 1, "bigger pictures", p["t"] - last_big))
            last_big = p["t"]
    return out


def main():
    path = sys.argv[1]
    span = float(sys.argv[2]) if len(sys.argv) > 2 else 600.0
    pics, inputs, reports, fps = parse(path)
    slot = 1000.0 / fps if fps else None
    print(f"{len(pics)} pictures, {len(inputs)} presses, fixed fps: {fps}")
    worst = []
    for at, what, still in starts(pics, inputs):
        after = [p for p in pics if at <= p["t"] <= at + span]
        before = [p for p in pics if p["t"] < at]
        if not after:
            continue
        still_s = "?" if still is None else f"{still / 1000:.1f}"
        print(f"\n== {what} at {at:.0f} ms, {still_s} s after the one before")
        print(f"{'came':>9} {'+came':>7} {'KB':>7} {'waited':>7} {'decoded':>8} {'drawn':>7} {'+drawn':>7}")
        prev = before[-1] if before else None
        gaps_came, gaps_drawn = [], []
        for p in after:
            came = p["t"] - prev["t"] if prev else float("nan")
            drawn = p["t"] + p["drawn"] if "drawn" in p else None
            prev_drawn = prev["t"] + prev["drawn"] if prev and "drawn" in prev else None
            d = drawn - prev_drawn if drawn is not None and prev_drawn is not None else float("nan")
            gaps_came.append(came)
            gaps_drawn.append(d)
            print(
                f"{p['t'] - at:9.1f} {came:7.1f} {p['bytes'] / 1024:7.1f} {p['read']:7.1f} "
                f"{p.get('decoded', float('nan')):8.1f} {p.get('drawn', float('nan')):7.1f} {d:7.1f}"
            )
            prev = p
        finite = lambda xs: [x for x in xs if x == x]
        c, d = max(finite(gaps_came), default=0), max(finite(gaps_drawn), default=0)
        print(f"   longest wait between pictures coming {c:.1f} ms, between pictures drawn {d:.1f} ms")
        worst.append((still, c, d, len(after)))
        near = [r for r in reports if at <= r[0] <= at + 1500]
        for t, r in near[:2]:
            keep = re.findall(r"(capture_p95|source_interval_p95|conversion_p95|encode_p95|send_p95|in_flight|limited_by): ([^,}]+)", r)
            print(f"   the other computer {t - at:.0f} ms after: " + ", ".join(f"{k} {v}" for k, v in keep))
    if worst and slot:
        print(f"\n== every start (a slot is {slot:.1f} ms)")
        print(f"{'still s':>8} {'pictures':>9} {'came gap':>9} {'drawn gap':>10}")
        for still, c, d, n in worst:
            s = "?" if still is None else f"{still / 1000:.1f}"
            print(f"{s:>8} {n:>9} {c / slot:8.1f}x {d / slot:9.1f}x")


if __name__ == "__main__":
    main()
