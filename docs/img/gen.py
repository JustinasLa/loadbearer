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
def hero():
    W, H = 1200, 540
    CYCLE = 8
    top, bottom = 58, 478  # canvas band between header and footer
    out = head(W, H, "One command split across a Linux server, a Windows PC and a Windows laptop by how much free CPU each has")
    out.append(f"""<style>
@keyframes job{{0%{{fill:{IDLE}}}6%{{fill:{GREEN}}}42%{{fill:{GREEN}}}50%{{fill:{IDLE}}}100%{{fill:{IDLE}}}}}
@keyframes done{{0%,72%{{opacity:0}}78%,96%{{opacity:1}}100%{{opacity:0}}}}
@keyframes flow{{to{{stroke-dashoffset:-32}}}}
@keyframes busy{{0%,100%{{opacity:.7}}50%{{opacity:1}}}}
.j{{fill:{IDLE};animation:job {CYCLE}s linear infinite}}
.done{{opacity:0;animation:done {CYCLE}s linear infinite}}
.flow{{stroke-dasharray:6 26;animation:flow .9s linear infinite}}
.ext{{animation:busy 2.4s ease-in-out infinite}}
</style>""")
    out.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PANEL}" stroke="{PANEL_EDGE}"/>')
    # header: command in a search-style field
    out.append(f'<rect x="16" y="13" width="380" height="32" rx="8" fill="{FIELD}" stroke="{NODE_EDGE}"/>')
    out.append(icon("terminal", 26, 20, 17, MUTED))
    out.append(f'<text x="52" y="34" class="m" font-size="13.5" fill="{BODY}">lb shard -n 24 -- ./simulate</text>')
    out.append(f'<circle cx="{W - 130}" cy="29" r="4" fill="{GREEN}"/>'
               f'<text x="{W - 118}" y="33.5" class="s" font-size="13" fill="{MUTED}">3 machines online</text>')
    out.append(f'<line x1="1" y1="{top}" x2="{W - 1}" y2="{top}" stroke="{RULE}"/>')
    # dotted canvas
    out.append(f'<rect x="1" y="{top + 1}" width="{W - 2}" height="{bottom - top - 2}" fill="url(#dots)"/>')

    # column labels
    for x, label in [(70, "You"), (410, "Scheduler"), (790, "Machines")]:
        out.append(f'<text x="{x}" y="{top + 34}" class="s" font-size="13" fill="{MUTED}">{label}</text>')

    mid = 278
    # you
    ux, uw, uh = 60, 210, 52
    out.append(f'<rect x="{ux}" y="{mid - uh / 2}" width="{uw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    out.append(icon("terminal", ux + 18, mid - 10, 20, BODY))
    out.append(f'<text x="{ux + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">Your terminal</text>')
    out.append(f'<g class="done"><text x="{ux + uw / 2}" y="{mid + 52}" class="s" font-size="13" font-weight="600" fill="{GREEN}" text-anchor="middle">✓ 24/24 succeeded</text>'
               f'<text x="{ux + uw / 2}" y="{mid + 72}" class="s" font-size="12" fill="{MUTED}" text-anchor="middle">output streamed back to you</text></g>')

    # scheduler
    sx, sw = 400, 210
    out.append(f'<rect x="{sx}" y="{mid - uh / 2}" width="{sw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    out.append(icon("network", sx + 18, mid - 10, 20, BODY))
    out.append(f'<text x="{sx + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">loadbearer</text>')
    out.append(f'<text x="{sx + sw / 2}" y="{mid + 52}" class="s" font-size="12" fill="{MUTED}" text-anchor="middle">checks every machine every 10 s</text>')
    out.append(f'<text x="{sx + sw / 2}" y="{mid + 70}" class="s" font-size="12" fill="{MUTED}" text-anchor="middle">and sends work where there\'s room</text>')

    # machines
    mx, mw, mh = 790, 380, 96
    machines = [  # name, icon, subtitle, cores, jobs, busy elsewhere, kept free
        ("contabo", "server", "Linux server", 8, 4, 0, 1),
        ("pc", "monitor", "Windows PC", 16, 10, 0, 0),
        ("laptop", "laptop", "Windows laptop", 22, 10, 3, 0),
    ]
    ys = [top + 52, top + 172, top + 292]

    # stagger job starts across machines in proportion, like the real run
    total = sum(m[4] for m in machines)
    seen = [0, 0, 0]
    delays = [[], [], []]
    for k in range(total):
        i = min((i for i in range(3) if seen[i] < machines[i][4]), key=lambda i: (seen[i] + 1) / machines[i][4])
        seen[i] += 1
        delays[i].append(0.35 + k * 0.1)

    edges = [(f"M{ux + uw} {mid} L{sx} {mid}", f"{total} jobs", (ux + uw + sx) / 2, mid)]
    nodes = []
    for i, ((name, ic, sub, cores, jobs, ext, res), y) in enumerate(zip(machines, ys)):
        cy = y + mh / 2
        edges.append((f"M{sx + sw} {mid} C {sx + sw + 60} {mid}, {mx - 140} {cy}, {mx - 80} {cy} L{mx} {cy}",
                      f"{jobs} jobs", mx - 62, cy))
        n = [f'<rect x="{mx}" y="{y}" width="{mw}" height="{mh}" rx="12" fill="{NODE}" stroke="{NODE_EDGE}"/>']
        n.append(tile(mx + 16, y + 18, ic, GREEN))
        n.append(f'<text x="{mx + 62}" y="{y + 32}" class="s" font-size="15" font-weight="700" fill="{TEXT}">{name}</text>')
        n.append(f'<text x="{mx + 62}" y="{y + 51}" class="s" font-size="12.5" fill="{MUTED}">{sub}</text>')
        n.append(f'<text x="{mx + 62}" y="{y + 76}" class="s" font-size="12.5" fill="{DIM}">'
                 f'{cores} cores · {"1 kept free" if res else (f"{ext} busy elsewhere" if ext else "idle before the run")}</text>')
        cols, cell, gap = 11, 12, 4
        gw = cols * (cell + gap) - gap
        gx = mx + mw - 18 - gw
        rows = (cores + cols - 1) // cols
        gy = cy - (rows * (cell + gap) - gap) / 2
        d = iter(delays[i])
        for c in range(cores):
            x = gx + (c % cols) * (cell + gap)
            yy = gy + (c // cols) * (cell + gap)
            if c < ext:
                n.append(f'<rect class="ext" x="{x}" y="{yy}" width="{cell}" height="{cell}" rx="3" fill="{ORANGE}"/>')
            elif c < ext + jobs:
                n.append(f'<rect class="j" style="animation-delay:{next(d):.2f}s" x="{x}" y="{yy}" width="{cell}" height="{cell}" rx="3"/>')
            elif c >= cores - res:
                n.append(f'<rect x="{x}" y="{yy}" width="{cell}" height="{cell}" rx="3" fill="url(#hatch)"/>')
            else:
                n.append(f'<rect x="{x}" y="{yy}" width="{cell}" height="{cell}" rx="3" fill="{IDLE}"/>')
        nodes.append("".join(n))

    for p, *_ in edges:
        out.append(f'<path d="{p}" fill="none" stroke="{GREEN}" stroke-width="2"/>')
        out.append(f'<path class="flow" d="{p}" fill="none" stroke="#7af0c4" stroke-width="2.5" stroke-linecap="round"/>')
    for _, label, lx, ly in edges:
        out.append(pill_label(lx, ly, label))
    out.extend(nodes)

    # footer legend
    out.append(f'<line x1="1" y1="{bottom}" x2="{W - 1}" y2="{bottom}" stroke="{RULE}"/>')
    fy = bottom + 35
    out.append(f'<line x1="18" y1="{fy - 4}" x2="36" y2="{fy - 4}" stroke="{GREEN}" stroke-width="2"/>'
               f'<text x="42" y="{fy}" class="s" font-size="12" fill="{MUTED}">Jobs sent</text>')
    x = 130
    for fill, label, wdt in [(GREEN, "Your jobs", 100), (ORANGE, "Busy with other work", 170), ("url(#hatch)", "Kept free", 100), (IDLE, "Idle", 60)]:
        out.append(f'<rect x="{x}" y="{fy - 10}" width="11" height="11" rx="3" fill="{fill}"/>'
                   f'<text x="{x + 17}" y="{fy}" class="s" font-size="12" fill="{MUTED}">{label}</text>')
        x += wdt
    out.append(f'<text x="{W - 18}" y="{fy}" class="s" font-size="14" font-weight="700" fill="{TEXT}" text-anchor="end">3 machines · 42 free cores</text>')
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
HOST     STATUS  OS       CORES  SLOTS  USED  FREE  BUSY  MEM_FREE  NOTE
contabo  online  linux    8      8(-1)  0     7     1.0   20.4G
pc       online  windows  16     16     0     16    1.0   6.2G
laptop   online  windows  22     22     0     19    3.7   17.2G     3 cores busy with other work

$ lb shard -n 24 -- 'sleep 2; echo "simulated part $LB_SHARD/$LB_SHARDS"'
lb: 24 shards
[shard 11@contabo] simulated part 11/24
[shard 9@pc] simulated part 9/24
[shard 1@laptop] simulated part 1/24
[shard 0@laptop] simulated part 0/24
…
24/24 succeeded; per host: contabo=4 laptop=10 pc=10

$ lb run -- 'echo hello from $LB_HOST'
lb: job d1262a16 running on laptop
hello from laptop
lb: job d1262a16 on laptop: succeeded (exit 0, 0.0s)"""


def colorize(line):
    e = esc(line)
    if line.startswith("$ "):
        return f'<tspan fill="{GREEN}">$</tspan><tspan fill="{TEXT}" font-weight="600">{e[1:]}</tspan>'
    if line.startswith(("HOST", "lb:")):
        return f'<tspan fill="{DIM}">{e}</tspan>'
    if line.startswith("24/24"):
        return f'<tspan fill="{GREEN}">{e}</tspan>'
    if line.startswith("[shard"):
        tag, rest = line.split("] ", 1)
        return f'<tspan fill="{BLUE}">{esc(tag)}]</tspan> <tspan fill="{BODY}">{esc(rest)}</tspan>'
    e = e.replace("online", f'<tspan fill="{GREEN}">online</tspan>')
    e = e.replace("3 cores busy with other work", f'<tspan fill="{ORANGE}">3 cores busy with other work</tspan>')
    return f'<tspan fill="{BODY}">{e}</tspan>'


def terminal():
    lines = TERM.split("\n")
    lh, top = 21, 76
    W, H = 900, top + lh * (len(lines) - 1) + 28
    out = head(W, H, "Real output of lb hosts, lb shard and lb run")
    out.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PAGE}" stroke="{PANEL_EDGE}"/>')
    # tab strip
    out.append(f'<path d="M1 44 V14 A13 13 0 0 1 14 1 H{W - 14} A13 13 0 0 1 {W - 1} 14 V44 Z" fill="{PANEL}"/>')
    out.append(f'<line x1="1" y1="44" x2="{W - 1}" y2="44" stroke="{RULE}"/>')
    out.append(f'<rect x="10" y="8" width="150" height="28" rx="7" fill="{FIELD}"/>')
    out.append(icon("terminal", 20, 13, 17, BODY))
    out.append(f'<text x="44" y="27" class="s" font-size="13" font-weight="600" fill="{TEXT}">Terminal</text>')
    out.append(f'<text x="{W - 18}" y="27" class="s" font-size="12.5" fill="{MUTED}" text-anchor="end">real output · contabo, pc, laptop</text>')
    for k, line in enumerate(lines):
        out.append(f'<text x="22" y="{top + k * lh}" class="m" font-size="13" xml:space="preserve">{colorize(line)}</text>')
    out.append("</svg>")
    return "\n".join(out)


for name, fn in [("hero", hero), ("how-it-works", how), ("terminal", terminal)]:
    with open(f"{OUT}/{name}.svg", "w") as f:
        f.write(fn())
