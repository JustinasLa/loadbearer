"""Generate the README illustrations: python3 docs/img/gen.py docs/img

Styled after T3 Code's environment map: near-black canvas with a dot grid,
rounded nodes with icon tiles and status dots, green edges for work in use.
"""

import html
import sys

OUT = sys.argv[1] if len(sys.argv) > 1 else "."

SANS = "Inter,-apple-system,BlinkMacSystemFont,'Segoe UI',Helvetica,Arial,sans-serif"
MONO = "'JetBrains Mono',ui-monospace,SFMono-Regular,Menlo,Consolas,'Liberation Mono',monospace"

PAGE = "#0d1014"  # outside panels, terminals
PANEL = "#0e1115"
PANEL_EDGE = "#232830"
RULE = "#1a1f26"
GRID = "#252d37"
NODE = "#111519"
NODE_EDGE = "#2f3439"
NODE_EDGE_HI = "#3d434a"
TILE = "#141e27"
FIELD = "#1c2128"
TEXT = "#f1f3f5"
BODY = "#dbe1e7"
MUTED = "#9aa3ab"
DIM = "#6f7981"
LINE = "#51585e"
GREEN = "#00bc7d"
GREEN_DIM = "#0a3c2f"
ORANGE = "#fe9a00"
BLUE = "#60a5fa"
IDLE = "#1f262e"

ICONS = {
    "laptop": '<path d="M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z"/><path d="M20.054 15.987H3.946"/>',
    "monitor": '<rect width="20" height="14" x="2" y="3" rx="2"/><path d="M8 21h8M12 17v4"/>',
    "server": '<rect width="20" height="8" x="2" y="2" rx="2"/><rect width="20" height="8" x="2" y="14" rx="2"/><path d="M6 6h.01M6 18h.01"/>',
    "terminal": '<path d="m7 11 2-2-2-2"/><path d="M11 13h4"/><rect width="18" height="18" x="3" y="3" rx="2"/>',
    "network": '<rect x="16" y="16" width="6" height="6" rx="1"/><rect x="2" y="16" width="6" height="6" rx="1"/><rect x="9" y="2" width="6" height="6" rx="1"/><path d="M5 16v-3a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v3"/><path d="M12 12V8"/>',
    "search": '<circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/>',
}


def esc(s):
    return html.escape(s, quote=False)


def icon(name, x, y, size=18, color=BODY):
    k = size / 24
    return (f'<g transform="translate({x},{y}) scale({k})" fill="none" stroke="{color}" '
            f'stroke-width="{1.7 / k * k:.2f}" stroke-linecap="round" stroke-linejoin="round">{ICONS[name]}</g>')


def head(w, h, label):
    return [
        f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {w} {h}" width="{w}" height="{h}" role="img" aria-label="{esc(label)}">',
        f"<style>.s{{font-family:{SANS}}} .m{{font-family:{MONO}}}"
        "@media (prefers-reduced-motion: reduce){*{animation:none!important}}</style>",
        f'<defs><pattern id="dots" width="16" height="16" patternUnits="userSpaceOnUse"><circle cx="8" cy="8" r="1" fill="{GRID}"/></pattern>'
        f'<pattern id="hatch" width="5" height="5" patternUnits="userSpaceOnUse" patternTransform="rotate(45)">'
        f'<rect width="5" height="5" fill="{IDLE}"/><line x1="0" y1="0" x2="0" y2="5" stroke="{LINE}" stroke-width="1.6"/></pattern></defs>',
    ]


def tile(x, y, name, dot=None, size=32):
    s = f'<rect x="{x}" y="{y}" width="{size}" height="{size}" rx="7" fill="{TILE}"/>'
    s += icon(name, x + (size - 18) / 2, y + (size - 18) / 2)
    if dot:
        s += f'<circle cx="{x + size - 2}" cy="{y + size - 2}" r="4.5" fill="{dot}" stroke="{NODE}" stroke-width="2"/>'
    return s


def pill_label(cx, cy, text, active=True):
    w = 16 + len(text) * 7.2
    edge = GREEN if active else NODE_EDGE
    dash = "" if active else ' stroke-dasharray="3 3"'
    return (f'<rect x="{cx - w / 2}" y="{cy - 12}" width="{w}" height="24" rx="12" fill="{PAGE}" stroke="{edge}"{dash}/>'
            f'<text x="{cx}" y="{cy + 4.5}" class="s" font-size="12.5" font-weight="{600 if active else 400}" '
            f'fill="{TEXT if active else MUTED}" text-anchor="middle">{esc(text)}</text>')


# ---------------------------------------------------------------- hero (the map)
RED = "#ef4444"
CYCLE = 12.0
T_OFF, T_BACK = 4.6, 11.7  # pc drops off, and comes back for the next loop
T_MOVE = 5.2  # its jobs restart on the other machines
T_DONE = 10.0


class Anim:
    """Collects one @keyframes rule per animated element; times are seconds into the loop."""

    def __init__(self):
        self.rules = []

    def add(self, prop, points):
        name = f"a{len(self.rules)}"
        steps = " ".join(f"{t / CYCLE * 100:.2f}%{{{prop}:{v}}}" for t, v in points)
        self.rules.append(f"@keyframes {name}{{{steps}}}")
        return f'style="animation:{name} {CYCLE:g}s linear infinite"'

    def job(self, start, end, kill=False):
        if kill:  # the machine dropped off: the job dies and the core goes idle
            pts = [(0, IDLE), (start, IDLE), (start + .25, GREEN), (T_OFF, GREEN), (T_OFF + .15, RED), (T_OFF + .7, IDLE), (CYCLE, IDLE)]
        else:
            pts = [(0, IDLE), (start, IDLE), (start + .25, GREEN), (end, GREEN), (end + .3, IDLE), (CYCLE, IDLE)]
        return self.add("fill", pts)

    def window(self, t0, t1, inside=1, outside=0, prop="opacity"):
        return self.add(prop, [(0, outside), (t0, outside), (t0 + .2, inside), (t1, inside), (t1 + .2, outside), (CYCLE, outside)])


def hero():
    W, H = 1200, 520
    top, bottom = 58, 462  # canvas band between header and footer
    a = Anim()
    body = []
    body.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PANEL}" stroke="{PANEL_EDGE}"/>')
    # header: the command in a search-style field
    body.append(f'<rect x="16" y="13" width="380" height="32" rx="8" fill="{FIELD}" stroke="{NODE_EDGE}"/>')
    body.append(icon("terminal", 26, 20, 17, MUTED))
    body.append(f'<text x="52" y="34" class="m" font-size="13.5" fill="{BODY}">lb shard -n 24 -- ./simulate</text>')
    body.append(f'<line x1="1" y1="{top}" x2="{W - 1}" y2="{top}" stroke="{RULE}"/>')
    body.append(f'<rect x="1" y="{top + 1}" width="{W - 2}" height="{bottom - top - 2}" fill="url(#dots)"/>')
    for x, label in [(70, "You"), (410, "Scheduler"), (790, "Machines")]:
        body.append(f'<text x="{x}" y="{top + 34}" class="s" font-size="13" fill="{MUTED}">{label}</text>')

    mid = 262
    # you
    ux, uw, uh = 60, 210, 52
    body.append(f'<rect x="{ux}" y="{mid - uh / 2}" width="{uw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    body.append(icon("terminal", ux + 18, mid - 10, 20, BODY))
    body.append(f'<text x="{ux + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">Your terminal</text>')
    body.append(f'<text {a.window(T_DONE, CYCLE - .4)} opacity="0" x="{ux + uw / 2}" y="{mid + 52}" class="s" font-size="13" font-weight="600" fill="{GREEN}" text-anchor="middle">✓ 24/24 succeeded</text>')
    # scheduler
    sx, sw = 400, 210
    body.append(f'<rect x="{sx}" y="{mid - uh / 2}" width="{sw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    body.append(icon("network", sx + 18, mid - 10, 20, BODY))
    body.append(f'<text x="{sx + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">loadbearer</text>')
    body.append(f'<text x="{sx + sw / 2}" y="{mid + 52}" class="s" font-size="12.5" fill="{MUTED}" text-anchor="middle">sends work where there\'s room</text>')

    # machines: name, icon, kind, cores, jobs, busy elsewhere, kept free, cores taken over from pc
    mx, mw, mh = 790, 380, 96
    machines = [
        ("contabo", "server", "Linux server", 8, 4, 0, 1, 3),
        ("pc", "monitor", "Windows PC", 16, 10, 0, 0, 0),
        ("laptop", "laptop", "Windows laptop", 22, 10, 3, 0, 7),
    ]
    ys = [top + 50, top + 156, top + 262]

    # stagger job starts across machines in proportion, like the real run
    def interleave(counts, t0, step):
        seen, out = [0] * len(counts), [[] for _ in counts]
        for k in range(sum(counts)):
            i = min((i for i in range(len(counts)) if seen[i] < counts[i]), key=lambda i: (seen[i] + 1) / counts[i])
            seen[i] += 1
            out[i].append(t0 + k * step)
        return out

    starts = interleave([m[4] for m in machines], 0.35, 0.1)
    moved = interleave([m[7] or 0 for m in machines if m[7]], T_MOVE, 0.12)
    moved = [moved[0], [], moved[1]]

    off = lambda inside, outside=None, prop="opacity": a.window(T_OFF, T_BACK, inside, 1 - inside if outside is None else outside, prop)
    edges, labels, nodes = [], [], []
    edges.append(f'<path d="M{ux + uw} {mid} L{sx} {mid}" fill="none" stroke="{GREEN}" stroke-width="2"/>'
                 f'<path class="flow" d="M{ux + uw} {mid} L{sx} {mid}" fill="none" stroke="#7af0c4" stroke-width="2.5" stroke-linecap="round"/>')
    labels.append(pill_label((ux + uw + sx) / 2, mid, "24 jobs"))
    for i, ((name, ic, kind, cores, jobs, ext, res, extra), y) in enumerate(zip(machines, ys)):
        cy = y + mh / 2
        p = f"M{sx + sw} {mid} C {sx + sw + 60} {mid}, {mx - 140} {cy}, {mx - 80} {cy} L{mx} {cy}"
        live = f'<path d="{p}" fill="none" stroke="{GREEN}" stroke-width="2"/><path class="flow" d="{p}" fill="none" stroke="#7af0c4" stroke-width="2.5" stroke-linecap="round"/>'
        lx = mx - 62
        if name == "pc":
            edges.append(f'<g {off(0)}>{live}</g>')
            edges.append(f'<path {off(1)} opacity="0" d="{p}" fill="none" stroke="{LINE}" stroke-width="1.5" stroke-dasharray="5 5"/>')
            labels.append(f'<g {off(0)}>{pill_label(lx, cy, f"{jobs} jobs")}</g>')
            labels.append(f'<g {off(1)} opacity="0">{pill_label(lx, cy, "offline", active=False)}</g>')
        else:
            edges.append(live)
            labels.append(f'<g {a.window(T_MOVE, T_BACK, 0, 1)}>{pill_label(lx, cy, f"{jobs} jobs")}</g>')
            labels.append(f'<g {a.window(T_MOVE, T_BACK)} opacity="0">{pill_label(lx, cy, f"{jobs + extra} jobs")}</g>')

        n = [f'<rect x="{mx}" y="{y}" width="{mw}" height="{mh}" rx="12" fill="{NODE}" stroke="{NODE_EDGE}"/>']
        n.append(tile(mx + 16, y + 18, ic))
        dot = f'<circle cx="{mx + 46}" cy="{y + 48}" r="4.5" fill="{GREEN}" stroke="{NODE}" stroke-width="2"'
        n.append(dot + (f' {off(ORANGE, GREEN, "fill")}/>' if name == "pc" else "/>"))
        n.append(f'<text x="{mx + 62}" y="{y + 32}" class="s" font-size="15" font-weight="700" fill="{TEXT}">{name}</text>')
        n.append(f'<text x="{mx + 62}" y="{y + 51}" class="s" font-size="12.5" fill="{MUTED}">{kind}</text>')
        note = f"{cores} cores" + (" · 1 kept free" if res else f" · {ext} busy elsewhere" if ext else "")
        if name == "pc":
            n.append(f'<text {off(0)} x="{mx + 62}" y="{y + 76}" class="s" font-size="12.5" fill="{DIM}">{note}</text>')
            n.append(f'<text {off(1)} opacity="0" x="{mx + 62}" y="{y + 76}" class="s" font-size="12.5" font-weight="600" fill="{ORANGE}">offline · jobs moved</text>')
        else:
            n.append(f'<text x="{mx + 62}" y="{y + 76}" class="s" font-size="12.5" fill="{DIM}">{note}</text>')
        cols, cell, gap = 11, 12, 4
        gx = mx + mw - 18 - (cols * (cell + gap) - gap)
        rows = (cores + cols - 1) // cols
        gy = cy - (rows * (cell + gap) - gap) / 2
        first = iter(starts[i])
        later = iter(enumerate(moved[i]))
        for c in range(cores):
            x, yy = gx + (c % cols) * (cell + gap), gy + (c // cols) * (cell + gap)
            r = f'x="{x}" y="{yy}" width="{cell}" height="{cell}" rx="3"'
            if c < ext:
                n.append(f'<rect class="ext" {r} fill="{ORANGE}"/>')
            elif c < ext + jobs:
                t = next(first)
                n.append(f'<rect {a.job(t, t + 6.0, kill=name == "pc")} {r} fill="{IDLE}"/>')
            elif c < ext + jobs + extra:
                j, t = next(later)
                n.append(f'<rect {a.job(t, 9.0 + j * 0.08)} {r} fill="{IDLE}"/>')
            elif c >= cores - res:
                n.append(f'<rect {r} fill="url(#hatch)"/>')
            else:
                n.append(f'<rect {r} fill="{IDLE}"/>')
        group = "".join(n)
        nodes.append(f'<g {off(.5, 1)}>{group}</g>' if name == "pc" else group)

    body += edges + labels + nodes

    # footer legend
    body.append(f'<line x1="1" y1="{bottom}" x2="{W - 1}" y2="{bottom}" stroke="{RULE}"/>')
    fy = bottom + 34
    body.append(f'<line x1="18" y1="{fy - 4}" x2="36" y2="{fy - 4}" stroke="{GREEN}" stroke-width="2"/>'
                f'<text x="42" y="{fy}" class="s" font-size="12" fill="{MUTED}">Jobs sent</text>'
                f'<line x1="122" y1="{fy - 4}" x2="140" y2="{fy - 4}" stroke="{LINE}" stroke-width="1.5" stroke-dasharray="4 3"/>'
                f'<text x="146" y="{fy}" class="s" font-size="12" fill="{MUTED}">Offline</text>')
    x = 225
    for fill, label, wdt in [(GREEN, "Your jobs", 100), (ORANGE, "Busy with other work", 170), ("url(#hatch)", "Kept free", 100)]:
        body.append(f'<rect x="{x}" y="{fy - 10}" width="11" height="11" rx="3" fill="{fill}"/>'
                    f'<text x="{x + 17}" y="{fy}" class="s" font-size="12" fill="{MUTED}">{label}</text>')
        x += wdt

    out = head(W, H, "24 jobs split across three machines; the PC goes offline and its jobs move to the other two")
    out.append("<style>@keyframes flow{to{stroke-dashoffset:-32}}@keyframes busy{0%,100%{opacity:.7}50%{opacity:1}}"
               ".flow{stroke-dasharray:6 26;animation:flow .9s linear infinite}.ext{animation:busy 2.4s ease-in-out infinite}"
               + "".join(a.rules) + "</style>")
    out += body
    out.append("</svg>")
    return "\n".join(out)


# ---------------------------------------------------------------- how it works
def term_box(x, y, w, h):
    return f'<rect x="{x}" y="{y}" width="{w}" height="{h}" rx="8" fill="{PAGE}" stroke="{PANEL_EDGE}"/>'


def how():
    W, H = 1200, 330
    out = head(W, H, "Step 1: you type one command. Step 2: loadbearer picks the machine with the most free CPU. Step 3: the output and exit code come back to you.")
    out.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PANEL}" stroke="{PANEL_EDGE}"/>')
    cw = W / 3
    steps = [
        ("You type one command", "From your terminal, a script, CI or an AI agent."),
        ("It picks the best machine", "The one with the most free CPU that fits the job."),
        ("The result comes back", "Live output, and the job's own exit code."),
    ]
    out.append(f'<line x1="1" y1="58" x2="{W - 1}" y2="58" stroke="{RULE}"/>')
    out.append(f'<line x1="1" y1="{H - 52}" x2="{W - 1}" y2="{H - 52}" stroke="{RULE}"/>')
    for i, (title, cap) in enumerate(steps):
        x = i * cw
        if i:
            out.append(f'<line x1="{x}" y1="1" x2="{x}" y2="{H - 1}" stroke="{RULE}"/>')
            out.append(f'<circle cx="{x}" cy="174" r="13" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>'
                       f'<path d="M{x - 3} {174 - 5} L{x + 3} 174 L{x - 3} {174 + 5}" fill="none" stroke="{MUTED}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>')
        out.append(f'<rect x="{x + 20}" y="16" width="26" height="26" rx="7" fill="{TILE}"/>'
                   f'<text x="{x + 33}" y="34" class="s" font-size="13" font-weight="700" fill="{GREEN}" text-anchor="middle">{i + 1}</text>')
        out.append(f'<text x="{x + 58}" y="34.5" class="s" font-size="15" font-weight="700" fill="{TEXT}">{title}</text>')
        out.append(f'<text x="{x + 20}" y="{H - 21}" class="s" font-size="13" fill="{MUTED}">{cap}</text>')
        ix, iy, iw, ih = x + 32, 86, cw - 64, 176
        if i == 0:
            out.append(term_box(ix, iy, iw, ih))
            out.append(f'<text x="{ix + 18}" y="{iy + 44}" class="m" font-size="14" fill="{BODY}"><tspan fill="{GREEN}">$</tspan> lb run -- npm test</text>')
            out.append(f'<text x="{ix + 18}" y="{iy + 92}" class="m" font-size="12.5" fill="{DIM}"># or many jobs at once:</text>')
            out.append(f'<text x="{ix + 18}" y="{iy + 120}" class="m" font-size="14" fill="{BODY}"><tspan fill="{GREEN}">$</tspan> lb shard -n 64 -- ./sim</text>')
        elif i == 1:
            rows = [("contabo", "server", 0.62, False), ("pc", "monitor", 0.12, True), ("laptop", "laptop", 0.45, False)]
            for k, (name, ic, busy, pick) in enumerate(rows):
                ry = iy + k * 60
                out.append(f'<rect x="{ix}" y="{ry}" width="{iw}" height="50" rx="10" fill="{NODE}" stroke="{GREEN if pick else NODE_EDGE}"/>')
                out.append(tile(ix + 10, ry + 10, ic, GREEN, 30))
                out.append(f'<text x="{ix + 52}" y="{ry + 30}" class="s" font-size="13.5" font-weight="700" fill="{TEXT}">{name}</text>')
                bx, bw = ix + 118, iw - 118 - 86
                out.append(f'<rect x="{bx}" y="{ry + 20}" width="{bw}" height="10" rx="5" fill="{IDLE}"/>'
                           f'<rect x="{bx}" y="{ry + 20}" width="{bw * busy:.0f}" height="10" rx="5" fill="{ORANGE}"/>')
                label = "✓ picked" if pick else f"{int(busy * 100)}% busy"
                out.append(f'<text x="{ix + iw - 12}" y="{ry + 30}" class="s" font-size="12.5" font-weight="{700 if pick else 400}" '
                           f'fill="{GREEN if pick else MUTED}" text-anchor="end">{label}</text>')
        else:
            out.append(term_box(ix, iy, iw, ih))
            lines = [(DIM, "lb: job 7f3c09ab running on pc"), (BODY, "Tests: 214 passed, 214 total"), (GREEN, "✓ succeeded (exit 0, 41.2s)")]
            for k, (col, t) in enumerate(lines):
                out.append(f'<text x="{ix + 18}" y="{iy + 50 + k * 34}" class="m" font-size="12.5" fill="{col}">{esc(t)}</text>')
    out.append("</svg>")
    return "\n".join(out)


# ---------------------------------------------------------------- terminal (real output)
TERM = r"""$ lb hosts
HOST     STATUS   OS       CORES  SLOTS  USED  FREE  BUSY  MEM_FREE  GPU                         NOTE
contabo  online   linux    8      8(-1)  0     7     0.9   20.4G     -
pc       online   windows  16     16     0     15    1.9   4.9G      1/1 RTX 2070 SUPER 8G       1 core busy with other work
laptop   online   windows  22     22     0     20    2.6   17.7G     1/1 RTX 4050 Laptop GPU 6G  2 cores busy with other work
colab    offline  linux    -      -      0     0     -     -         -                           no Colab runtime connected …

$ lb shard -n 24 -- 'sleep 2; echo "simulated part $LB_SHARD/$LB_SHARDS"'
lb: 24 shards
[shard 7@contabo] simulated part 7/24
[shard 11@pc] simulated part 11/24
[shard 0@laptop] simulated part 0/24
…
24/24 succeeded; per host: contabo=4 laptop=14 pc=6

$ lb shard --auto --gpus 1 -- 'nvidia-smi --query-gpu=name --format=csv,noheader'
lb: 2 shards
[shard 1@laptop] NVIDIA GeForce RTX 4050 Laptop GPU
[shard 0@pc] NVIDIA GeForce RTX 2070 SUPER
2/2 succeeded; per host: laptop=1 pc=1"""


def colorize(line):
    e = esc(line)
    if line.startswith("$ "):
        return f'<tspan fill="{GREEN}">$</tspan><tspan fill="{TEXT}" font-weight="600">{e[1:]}</tspan>'
    if line.startswith(("HOST", "lb:")):
        return f'<tspan fill="{DIM}">{e}</tspan>'
    if "succeeded; per host" in line:
        return f'<tspan fill="{GREEN}">{e}</tspan>'
    if line.startswith("[shard"):
        tag, rest = line.split("] ", 1)
        return f'<tspan fill="{BLUE}">{esc(tag)}]</tspan> <tspan fill="{BODY}">{esc(rest)}</tspan>'
    e = e.replace("online", f'<tspan fill="{GREEN}">online</tspan>')
    for busy in ("1 core busy with other work", "2 cores busy with other work"):
        e = e.replace(busy, f'<tspan fill="{ORANGE}">{busy}</tspan>')
    e = e.replace("offline", f'<tspan fill="{MUTED}">offline</tspan>')
    e = e.replace("no Colab runtime connected …", f'<tspan fill="{DIM}">no Colab runtime connected …</tspan>')
    return f'<tspan fill="{BODY}">{e}</tspan>'


def terminal():
    lines = TERM.split("\n")
    lh, top = 21, 76
    W, H = 1040, top + lh * (len(lines) - 1) + 28
    out = head(W, H, "Real output of lb hosts, lb shard and lb run")
    out.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PAGE}" stroke="{PANEL_EDGE}"/>')
    # tab strip
    out.append(f'<path d="M1 44 V14 A13 13 0 0 1 14 1 H{W - 14} A13 13 0 0 1 {W - 1} 14 V44 Z" fill="{PANEL}"/>')
    out.append(f'<line x1="1" y1="44" x2="{W - 1}" y2="44" stroke="{RULE}"/>')
    out.append(f'<rect x="10" y="8" width="150" height="28" rx="7" fill="{FIELD}"/>')
    out.append(icon("terminal", 20, 13, 17, BODY))
    out.append(f'<text x="44" y="27" class="s" font-size="13" font-weight="600" fill="{TEXT}">Terminal</text>')
    out.append(f'<text x="{W - 18}" y="27" class="s" font-size="12.5" fill="{MUTED}" text-anchor="end">real output · contabo, pc, laptop, colab</text>')
    for k, line in enumerate(lines):
        out.append(f'<text x="22" y="{top + k * lh}" class="m" font-size="13" xml:space="preserve">{colorize(line)}</text>')
    out.append("</svg>")
    return "\n".join(out)


for name, fn in [("hero", hero), ("how-it-works", how), ("terminal", terminal)]:
    with open(f"{OUT}/{name}.svg", "w") as f:
        f.write(fn())
