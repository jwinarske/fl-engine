"""TEMPORARY: what the frames shown long after the one before did.

python3 -I frames.py LOG [LOG...]   LOG is what FL_MEASURE named.
python3 -I frames.py --check        made-up logs whose answers are known

A gap is from one present call's return to the next's, on the raster thread:
not from one picture on the screen to the next. The part of it before the app
asked for the frame that ends it is idle; what is left is the frame's.
"""
import bisect
import statistics as st
import sys

LONG = 25_000
LEAST = 2_000  # below this, a stage is not called a gap's cause
STAGES = ["asked-wait", "ui-frame", "submit-wait", "ui-step", "raster-frame", "record", "acquire",
          "submit", "present", "image", "early-upload", "atlas", "atlas-settle", "images-settle",
          "snapshots"]
COUNTS = ["passes", "draws", "subs", "pipes", "waits", "rebuilds", "bytes"]


def parse(lines):
    out = []
    for line in lines:
        w = line.split()
        try:
            out.append((int(w[0]), int(w[1]), w[2], dict(x.split("=", 1) for x in w[3:])))
        except (ValueError, IndexError):
            continue  # a line cut off at the end
    return sorted(out, key=lambda e: e[0])


def end(e):
    return e[0] + e[1]


def overlap(a, b, t0, t1):
    return max(0, min(b, t1) - max(a, t0))


def union(spans, t0, t1):
    total, at = 0, t0
    for a, b in sorted(spans):
        a, b = max(a, at), min(b, t1)
        if b > a:
            total += b - a
            at = b
    return total


def gaps(ev):
    by = {}
    for e in ev:
        by.setdefault(e[2], []).append(e)
    ui = by.get("ui-frame", [])
    starts = [u[0] for u in ui]
    submits = {}
    for s in by.get("submit-wait", []):
        submits.setdefault(s[3].get("scene"), []).append(s)
    used = set()
    shown = []
    for f in by.get("raster-frame", []):
        before = [s for s in submits.get(f[3].get("scene"), []) if end(s) <= f[0]]
        s = before[-1] if before else None
        new = s is not None and id(s) not in used
        if new:
            used.add(id(s))
        if f[3].get("presented") == "0":
            continue
        shown.append((f, s if new else None))
    rows = []
    for (a, _), (b, s) in zip(shown, shown[1:]):
        t0, t1 = end(a), end(b)
        r = dict.fromkeys(STAGES + COUNTS, 0)
        u = None
        if s:
            i = bisect.bisect_right(starts, s[0]) - 1
            if i >= 0 and s[0] <= end(ui[i]):
                u = ui[i]
        asked = t1 if s is None else (u[0] - int(u[3].get("asked_ago", 0)) if u else s[0])
        frm = min(max(t0, asked), t1)
        r.update(at=t0, gap=t1 - t0, unasked=frm - t0, work=t1 - frm, redrawn=s is None,
                 late=int(u[3].get("late", 0)) if u else 0)
        every = []
        for n in STAGES[1:]:
            for e in by.get(n, []):
                r[n] += overlap(e[0], end(e), frm, t1)
                if n in ("ui-frame", "ui-step", "raster-frame", "early-upload"):
                    every.append((e[0], end(e)))
        if u:
            r["asked-wait"] = overlap(asked, u[0], frm, t1)
            every.append((asked, u[0]))
        r["ui-step before asking"] = sum(overlap(e[0], end(e), t0, frm) for e in by.get("ui-step", []))
        r["raster other"] = max(0, r["raster-frame"] - sum(r[k] for k in ("record", "acquire", "submit", "present")))
        r["neither thread"] = r["work"] - union(every, frm, t1)
        for k in ("subs", "pipes", "waits", "rebuilds"):
            r[k] = int(b[3].get(k, 0))
        for e in by.get("record", []):
            if b[0] <= e[0] <= end(b):
                r["passes"], r["draws"] = int(e[3]["passes"]), int(e[3]["draws"])
        r["bytes"] = sum(int(e[3]["bytes"]) for n in ("image", "atlas") for e in by.get(n, []) if t0 <= e[0] < t1)
        rows.append(r)
    return rows


def kind(r):
    if r["gap"] <= LONG:
        return "short"
    if r["redrawn"]:
        return "redrawn"
    if r["work"] <= LONG:
        return "idle"
    return "first" if r["unasked"] > 5_000 else "slow"


def cause(r):
    parts = {k: r[k] for k in ("asked-wait", "ui-step", "record", "acquire", "submit", "present",
                               "early-upload", "raster other", "neither thread")}
    parts["ui-frame"] = r["ui-frame"] - r["submit-wait"]
    # Waiting while the app's thread did something else is that thing's.
    parts["asked-wait"] = max(0, r["asked-wait"] - r["ui-step"])
    k = max(parts, key=parts.get)
    return k if parts[k] >= LEAST else "nothing over 2 ms"


def main(path):
    ev = parse(open(path, encoding="utf-8", errors="replace"))
    rows = gaps(ev)
    group = {}
    for r in rows:
        group.setdefault(kind(r), []).append(r)
    n = {k: len(group.get(k, [])) for k in ("short", "idle", "redrawn", "first", "slow")}
    print(f"== {path}\n{len(rows)} gaps: {n['short']} up to 25 ms; longer: {n['slow']} slow, with a frame "
          f"asked for at once; {n['first']} slow after being idle; {n['idle']} idle only; "
          f"{n['redrawn']} drawn again with no new frame")
    cols = [("up to 25 ms", group.get("short", [])), ("slow", group.get("slow", [])),
            ("slow after idle", group.get("first", []))]
    print(f"{'medians, us':22}" + "".join(f"{c[0]:>16}" for c in cols) + f"{'slow, max':>12}")
    for k in ["gap", "work", "late"] + STAGES + ["raster other", "neither thread"] + COUNTS:
        vals = [[r[k] for r in c[1]] for c in cols]
        print(f"{k:22}" + "".join(f"{(st.median(v) if v else 0):16.0f}" for v in vals)
              + f"{max(vals[1], default=0):12.0f}")
    busy = [r["ui-step before asking"] for r in group.get("idle", [])]
    print(f"idle gaps: the app's thread was busy before asking {max(busy, default=0) / 1e3:.1f} ms at most, "
          f"{sum(b > LEAST for b in busy)} of them over 2 ms")
    for name in ("slow", "first"):
        tops = {}
        for r in group.get(name, []):
            tops[cause(r)] = tops.get(cause(r), 0) + 1
        print(f"{name}: the largest part was " + (", ".join(f"{k} {v}" for k, v in sorted(tops.items(), key=lambda x: -x[1])) or "-"))
    print("the twelve longest, idle time left out, ms:")
    for r in sorted(group.get("slow", []) + group.get("first", []), key=lambda r: -r["work"])[:12]:
        print(f"  at {r['at'] / 1e6:.2f}s {r['work'] / 1e3:.1f}: " + " ".join(
            f"{k}={r[k] / 1e3:.1f}" for k in STAGES + ["raster other", "neither thread"] if r[k] > 500)
            + f" passes={r['passes']} subs={r['subs']} pipes={r['pipes']} KiB={r['bytes'] // 1024}")


def check():
    def frame(asked, ui, built, raster, done, scene, acquire=0):
        return [f"{ui} {built - ui} ui-frame late=0 asked_ago={ui - asked} next_asked=1",
                f"{built - 10} 5 submit-wait scene={scene}",
                f"{raster} {done - raster} raster-frame scene={scene} subs=1 pipes=0 waits=0 rebuilds=0 presented=1",
                f"{raster} {acquire} acquire"]
    ms = 1000
    first = frame(0, 1 * ms, 5 * ms, 5 * ms, 8 * ms, "a")
    cases = {
        # Built for 70 ms, with the frame after begun before the raster thread got to it.
        "slow ui-frame": first + frame(2 * ms, 17 * ms, 87 * ms, 92 * ms, 95 * ms, "b")
        + frame(20 * ms, 88 * ms, 91 * ms, 95 * ms, 98 * ms, "c"),
        "idle": first + frame(500 * ms, 510 * ms, 512 * ms, 512 * ms, 515 * ms, "b"),
        "slow acquire": first + frame(2 * ms, 17 * ms, 20 * ms, 20 * ms, 60 * ms, "b", 38 * ms),
        "first acquire": first + frame(500 * ms, 510 * ms, 512 * ms, 512 * ms, 552 * ms, "b", 38 * ms),
        "slow asked-wait": first + frame(6 * ms, 70 * ms, 72 * ms, 72 * ms, 75 * ms, "b"),
        "redrawn": first + [f"{200 * ms} 3000 raster-frame scene=a presented=1"],
        # A scene at an address used before is a new one.
        "slow ui-step": first + frame(2 * ms, 60 * ms, 62 * ms, 62 * ms, 64 * ms, "a")
        + [f"{3 * ms} {56 * ms} ui-step kind=message"],
    }
    for want, lines in cases.items():
        r = gaps(parse(lines))[0]
        got = kind(r) if kind(r) in ("idle", "redrawn") else f"{kind(r)} {cause(r)}"
        print("ok  " if got == want else "BAD ", want, "->", got)


if sys.argv[1:] == ["--check"]:
    check()
else:
    for p in sys.argv[1:]:
        main(p)
