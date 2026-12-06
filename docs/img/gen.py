"""Generate the README illustrations: python3 docs/img/gen.py docs/img

Styled after T3 Code's environment map: near-black canvas with a dot grid,
rounded nodes with icon tiles and status dots, green edges for work in use.

social.svg is GitHub's social preview (Settings > General > Social preview).
GitHub wants a PNG, so render it with Inter and JetBrains Mono installed, e.g.
with chrome-headless-shell (Playwright ships one):
    chrome-headless-shell --hide-scrollbars --window-size=1280,640 \\
        --screenshot=docs/img/social.png file://$PWD/docs/img/social.svg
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
    "cloud": '<path d="M17.5 19H9a7 7 0 1 1 6.71-9h1.79a4.5 4.5 0 1 1 0 9Z"/>',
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


def pill_label(cx, cy, text, active=True, dashed=None):
    w = 16 + len(text) * 7.2
    edge = GREEN if active else NODE_EDGE
    dash = ' stroke-dasharray="3 3"' if (not active if dashed is None else dashed) else ""
    return (f'<rect x="{cx - w / 2}" y="{cy - 12}" width="{w}" height="24" rx="12" fill="{PAGE}" stroke="{edge}"{dash}/>'
            f'<text x="{cx}" y="{cy + 4.5}" class="s" font-size="12.5" font-weight="{600 if active else 400}" '
            f'fill="{TEXT if active else MUTED}" text-anchor="middle">{esc(text)}</text>')


# ---------------------------------------------------------------- hero (the map)
RED = "#ef4444"
CYCLE = 12.0
T_OFF, T_BACK = 4.6, 11.7  # pc drops off, and comes back for the next loop
T_MOVE = 5.2  # its jobs restart on the other machines
T_DONE = 10.0
T_GPU, T_GPU_END = 1.4, 9.6  # the Colab training job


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


def gpu_bar(x, y, label, fill_anim="", text_anim="", busy_anim=None):
    """A GPU as one wide cell, labelled; lights up green while a job holds it."""
    s = f'<rect {fill_anim} x="{x}" y="{y}" width="172" height="20" rx="4" fill="{IDLE}"/>'
    s += f'<text {text_anim} x="{x + 8}" y="{y + 14.5}" class="s" font-size="12.5" font-weight="600" fill="{MUTED}">GPU · {esc(label)}</text>'
    if busy_anim:
        s += f'<text {busy_anim} opacity="0" x="{x + 164}" y="{y + 14.5}" class="s" font-size="12.5" font-weight="700" fill="#04261b" text-anchor="end">training</text>'
    return s


def hero():
    W, H = 1200, 558
    top, bottom = 58, 498  # canvas band between header and footer
    a = Anim()
    body = []
    body.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PANEL}" stroke="{PANEL_EDGE}"/>')
    # header: the command in a search-style field
    for fx, fw, cmd in [(16, 300, "lb shard -n 24 -- ./simulate"), (326, 420, "lb run --requires colab --gpus 1 -- ./train")]:
        body.append(f'<rect x="{fx}" y="13" width="{fw}" height="32" rx="8" fill="{FIELD}" stroke="{NODE_EDGE}"/>')
        body.append(icon("terminal", fx + 10, 20, 17, MUTED))
        body.append(f'<text x="{fx + 36}" y="34" class="m" font-size="13.5" fill="{BODY}">{cmd}</text>')
    body.append(f'<line x1="1" y1="{top}" x2="{W - 1}" y2="{top}" stroke="{RULE}"/>')
    body.append(f'<rect x="1" y="{top + 1}" width="{W - 2}" height="{bottom - top - 2}" fill="url(#dots)"/>')
    for x, label in [(50, "You"), (370, "Scheduler"), (750, "Machines")]:
        body.append(f'<text x="{x}" y="{top + 34}" class="s" font-size="13" fill="{MUTED}">{label}</text>')

    mid = top + 235
    # you
    ux, uw, uh = 40, 210, 52
    body.append(f'<rect x="{ux}" y="{mid - uh / 2}" width="{uw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    body.append(icon("terminal", ux + 18, mid - 10, 20, BODY))
    body.append(f'<text x="{ux + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">Your terminal</text>')
    body.append(f'<text {a.window(T_DONE, CYCLE - .4)} opacity="0" x="{ux + uw / 2}" y="{mid + 52}" class="s" font-size="13" font-weight="600" fill="{GREEN}" text-anchor="middle">✓ 25/25 succeeded</text>')
    # scheduler
    sx, sw = 360, 210
    body.append(f'<rect x="{sx}" y="{mid - uh / 2}" width="{sw}" height="{uh}" rx="26" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>')
    body.append(icon("network", sx + 18, mid - 10, 20, BODY))
    body.append(f'<text x="{sx + 48}" y="{mid + 5.5}" class="s" font-size="15" font-weight="700" fill="{TEXT}">loadbearer</text>')
    body.append(f'<text x="{sx + sw / 2}" y="{mid + 52}" class="s" font-size="12.5" fill="{MUTED}" text-anchor="middle">sends work where there\'s room</text>')

    # machines: name, icon, kind, cores, jobs, busy elsewhere, kept free, cores taken over from pc
    mx, mw, mh = 740, 440, 86
    machines = [
        ("server", "server", "Linux server · no GPU", 8, 4, 0, 1, 3),
        ("pc", "monitor", "Windows PC · 1 GPU", 16, 10, 0, 0, 0),
        ("laptop", "laptop", "Windows laptop · 1 GPU", 22, 10, 3, 0, 7),
    ]
    ys = [top + 48 + i * 96 for i in range(4)]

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
    labels.append(pill_label((ux + uw + sx) / 2, mid, "25 jobs"))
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
        n.append(tile(mx + 16, y + 17, ic))
        dot = f'<circle cx="{mx + 46}" cy="{y + 47}" r="4.5" fill="{GREEN}" stroke="{NODE}" stroke-width="2"'
        n.append(dot + (f' {off(ORANGE, GREEN, "fill")}/>' if name == "pc" else "/>"))
        n.append(f'<text x="{mx + 62}" y="{y + 30}" class="s" font-size="16" font-weight="700" fill="{TEXT}">{name}</text>')
        n.append(f'<text x="{mx + 62}" y="{y + 50}" class="s" font-size="13" fill="{MUTED}">{kind}</text>')
        note = f"{cores} cores" + (" · 1 kept free" if res else f" · {ext} busy elsewhere" if ext else "")
        if name == "pc":
            n.append(f'<text {off(0)} x="{mx + 62}" y="{y + 71}" class="s" font-size="13" fill="{DIM}">{note}</text>')
            n.append(f'<text {off(1)} opacity="0" x="{mx + 62}" y="{y + 71}" class="s" font-size="13" font-weight="600" fill="{ORANGE}">offline · jobs moved</text>')
        else:
            n.append(f'<text x="{mx + 62}" y="{y + 71}" class="s" font-size="13" fill="{DIM}">{note}</text>')
        cols, cell, gap = 11, 12, 4
        gx = mx + mw - 18 - (cols * (cell + gap) - gap)
        rows = (cores + cols - 1) // cols
        gpu = {"pc": "RTX 2070 SUPER", "laptop": "RTX 4050 Laptop"}.get(name)
        block = rows * (cell + gap) - gap + (26 if gpu else 0)
        gy = y + (mh - block) / 2
        if gpu:
            n.append(gpu_bar(gx, gy + block - 20, gpu))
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

    # colab: paid, so it only takes jobs that ask for it (here: the training job)
    y = ys[3]
    cy = y + mh / 2
    p = f"M{sx + sw} {mid} C {sx + sw + 60} {mid}, {mx - 140} {cy}, {mx - 80} {cy} L{mx} {cy}"
    gpu_on = a.window(T_GPU, T_GPU_END)
    edges.append(f'<path d="{p}" fill="none" stroke="{LINE}" stroke-width="1.5"/>')
    edges.append(f'<g {gpu_on} opacity="0"><path d="{p}" fill="none" stroke="{GREEN}" stroke-width="2"/>'
                 f'<path class="flow" d="{p}" fill="none" stroke="#7af0c4" stroke-width="2.5" stroke-linecap="round"/></g>')
    labels.append(f'<g {a.window(T_GPU, T_GPU_END, 0, 1)}>{pill_label(mx - 62, cy, "opt-in", active=False, dashed=False)}</g>')
    labels.append(f'<g {gpu_on} opacity="0">{pill_label(mx - 62, cy, "1 GPU job")}</g>')
    n = [f'<rect x="{mx}" y="{y}" width="{mw}" height="{mh}" rx="12" fill="{NODE}" stroke="{NODE_EDGE}"/>']
    n.append(tile(mx + 16, y + 17, "cloud", GREEN))
    n.append(f'<text x="{mx + 62}" y="{y + 30}" class="s" font-size="16" font-weight="700" fill="{TEXT}">colab</text>')
    n.append(f'<text x="{mx + 62}" y="{y + 50}" class="s" font-size="13" fill="{MUTED}">Google Colab · paid GPU</text>')
    n.append(f'<text x="{mx + 62}" y="{y + 71}" class="s" font-size="13" fill="{DIM}">only --requires colab jobs</text>')
    gx = mx + mw - 18 - 172
    gy = y + (mh - 38) / 2
    n.append(f'<rect {a.job(T_GPU, T_GPU_END)} x="{gx}" y="{gy}" width="12" height="12" rx="3" fill="{IDLE}"/>'
             f'<rect x="{gx + 16}" y="{gy}" width="12" height="12" rx="3" fill="{IDLE}"/>')
    n.append(gpu_bar(gx, gy + 18, "A100", a.job(T_GPU, T_GPU_END), a.window(T_GPU, T_GPU_END, "#04261b", MUTED, "fill"), a.window(T_GPU, T_GPU_END)))
    nodes.append("".join(n))

    body += edges + labels + nodes

    # footer legend
    body.append(f'<line x1="1" y1="{bottom}" x2="{W - 1}" y2="{bottom}" stroke="{RULE}"/>')
    fy = bottom + 34
    body.append(f'<line x1="18" y1="{fy - 4}" x2="36" y2="{fy - 4}" stroke="{GREEN}" stroke-width="2"/>'
                f'<text x="42" y="{fy}" class="s" font-size="13" fill="{MUTED}">Jobs sent</text>'
                f'<line x1="122" y1="{fy - 4}" x2="140" y2="{fy - 4}" stroke="{LINE}" stroke-width="1.5"/>'
                f'<text x="146" y="{fy}" class="s" font-size="13" fill="{MUTED}">Opt-in only</text>'
                f'<line x1="240" y1="{fy - 4}" x2="258" y2="{fy - 4}" stroke="{LINE}" stroke-width="1.5" stroke-dasharray="4 3"/>'
                f'<text x="264" y="{fy}" class="s" font-size="13" fill="{MUTED}">Offline</text>')
    x = 345
    for fill, label, wdt in [(GREEN, "Your jobs", 100), (ORANGE, "Busy with other work", 170), ("url(#hatch)", "Kept free", 100)]:
        body.append(f'<rect x="{x}" y="{fy - 10}" width="11" height="11" rx="3" fill="{fill}"/>'
                    f'<text x="{x + 17}" y="{fy}" class="s" font-size="13" fill="{MUTED}">{label}</text>')
        x += wdt

    out = head(W, H, "24 jobs split across server, pc and laptop while a training job runs on a Colab GPU; pc goes offline and its jobs move to server and laptop")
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
    W, H = 1200, 380
    out = head(W, H, "Step 1: you type one command, here a GPU job. Step 2: loadbearer picks a machine whose GPU is free; pc's GPU is busy and the paid Colab GPU is opt-in. Step 3: the output and exit code come back to you.")
    out.append(f'<rect x=".5" y=".5" width="{W - 1}" height="{H - 1}" rx="14" fill="{PANEL}" stroke="{PANEL_EDGE}"/>')
    cw = W / 3
    steps = [
        ("You type one command", "From your terminal, a script, CI or an AI agent."),
        ("It picks the best machine", "Most free CPU, or a GPU nothing else is using."),
        ("The result comes back", "Live output, and the job's own exit code."),
    ]
    mid = 58 + (H - 110) / 2
    out.append(f'<line x1="1" y1="58" x2="{W - 1}" y2="58" stroke="{RULE}"/>')
    out.append(f'<line x1="1" y1="{H - 52}" x2="{W - 1}" y2="{H - 52}" stroke="{RULE}"/>')
    for i, (title, cap) in enumerate(steps):
        x = i * cw
        if i:
            out.append(f'<line x1="{x}" y1="1" x2="{x}" y2="{H - 1}" stroke="{RULE}"/>')
            out.append(f'<circle cx="{x}" cy="{mid}" r="13" fill="{NODE}" stroke="{NODE_EDGE_HI}"/>'
                       f'<path d="M{x - 3} {mid - 5} L{x + 3} {mid} L{x - 3} {mid + 5}" fill="none" stroke="{MUTED}" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"/>')
        out.append(f'<rect x="{x + 20}" y="16" width="26" height="26" rx="7" fill="{TILE}"/>'
                   f'<text x="{x + 33}" y="34" class="s" font-size="13" font-weight="700" fill="{GREEN}" text-anchor="middle">{i + 1}</text>')
        out.append(f'<text x="{x + 58}" y="34.5" class="s" font-size="15" font-weight="700" fill="{TEXT}">{title}</text>')
        out.append(f'<text x="{x + 20}" y="{H - 21}" class="s" font-size="13" fill="{MUTED}">{cap}</text>')
        ix, iy, iw, ih = x + 32, 80, cw - 64, 228
        if i == 0:
            out.append(term_box(ix, iy + 26, iw, ih - 52))
            out.append(f'<text x="{ix + 18}" y="{iy + 76}" class="m" font-size="14" fill="{BODY}"><tspan fill="{GREEN}">$</tspan> lb run --gpus 1 -- ./render</text>')
            out.append(f'<text x="{ix + 18}" y="{iy + 122}" class="m" font-size="12.5" fill="{DIM}"># or plain CPU work:</text>')
            out.append(f'<text x="{ix + 18}" y="{iy + 148}" class="m" font-size="14" fill="{BODY}"><tspan fill="{GREEN}">$</tspan> lb run -- npm test</text>')
        elif i == 1:
            # name, icon, GPU use (None: no GPU), label, picked
            rows = [("server", "server", None, "no GPU", False), ("pc", "monitor", 0.87, "GPU busy: a game", False),
                    ("laptop", "laptop", 0.0, "✓ GPU free", True), ("colab", "cloud", None, "paid: opt-in only", False)]
            for k, (name, ic, use, label, pick) in enumerate(rows):
                ry = iy + k * 58
                out.append(f'<rect x="{ix}" y="{ry}" width="{iw}" height="48" rx="10" fill="{NODE}" stroke="{GREEN if pick else NODE_EDGE}"/>')
                out.append(tile(ix + 9, ry + 9, ic, GREEN, 30))
                out.append(f'<text x="{ix + 50}" y="{ry + 29}" class="s" font-size="13.5" font-weight="700" fill="{TEXT}">{name}</text>')
                bx, bw = ix + 112, 70
                if use is not None:
                    out.append(f'<rect x="{bx}" y="{ry + 19}" width="{bw}" height="10" rx="5" fill="{IDLE}"/>')
                    if use:
                        out.append(f'<rect x="{bx}" y="{ry + 19}" width="{bw * use:.0f}" height="10" rx="5" fill="{ORANGE}"/>')
                out.append(f'<text x="{ix + iw - 12}" y="{ry + 29}" class="s" font-size="12.5" font-weight="{700 if pick else 400}" '
                           f'fill="{GREEN if pick else MUTED}" text-anchor="end">{esc(label)}</text>')
        else:
            out.append(term_box(ix, iy + 26, iw, ih - 52))
            lines = [(DIM, "lb: job 7f3c09ab running on laptop"), (BODY, "frame 1 rendered on RTX 4050"), (GREEN, "✓ succeeded (exit 0, 38.4s)")]
            for k, (col, t) in enumerate(lines):
                out.append(f'<text x="{ix + 18}" y="{iy + 76 + k * 34}" class="m" font-size="12.5" fill="{col}">{esc(t)}</text>')
    out.append("</svg>")
    return "\n".join(out)


# ---------------------------------------------------------------- terminal (real output)
TERM = r"""$ lb hosts
HOST     STATUS  OS       CORES  SLOTS  USED  FREE  BUSY  MEM_FREE  GPU                         NOTE
server   online  linux    8      8(-1)  0     7     0.2   20.4G     -
pc       online  windows  16     16     0     15    1.9   5.3G      1/1 RTX 2070 SUPER 8G       1 core busy with other work
laptop   online  windows  22     22     0     22    0.9   17.7G     1/1 RTX 4050 Laptop GPU 6G
colab    online  linux    2      2      0     2     0.1   11.4G     1/1 Tesla T4 15G            only for --requires colab

$ lb shard -n 24 -- 'sleep 2; echo "simulated part $LB_SHARD/$LB_SHARDS"'
lb: 24 shards
[shard 4@server] simulated part 4/24
[shard 2@pc] simulated part 2/24
[shard 0@laptop] simulated part 0/24
…
24/24 succeeded; per host: laptop=12 pc=8 server=4

$ lb shard --auto --gpus 1 -- 'nvidia-smi --query-gpu=name --format=csv,noheader'
lb: 2 shards
[shard 1@pc] NVIDIA GeForce RTX 2070 SUPER
[shard 0@laptop] NVIDIA GeForce RTX 4050 Laptop GPU
2/2 succeeded; per host: laptop=1 pc=1

$ lb run --requires colab --gpus 1 -- 'python3 -c "import torch; …"'
lb: job 321e2fda running on colab
Tesla T4: 19.2 TFLOPS fp16
lb: job 321e2fda on colab: succeeded (exit 0, 12.0s)"""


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
    e = e.replace("only for --requires colab", f'<tspan fill="{DIM}">only for --requires colab</tspan>')
    for busy in ("1 core busy with other work", "2 cores busy with other work"):
        e = e.replace(busy, f'<tspan fill="{ORANGE}">{busy}</tspan>')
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
    for k, line in enumerate(lines):
        out.append(f'<text x="22" y="{top + k * lh}" class="m" font-size="13" xml:space="preserve">{colorize(line)}</text>')
    out.append("</svg>")
    return "\n".join(out)


# ---------------------------------------------------------------- social preview
def social():
    """GitHub's social preview card: the tagline beside a still of the hero map."""
    W, H = 1280, 640
    out = head(W, H, "loadbearer: turn the computers you already own into one big one")
    out.append(f'<rect width="{W}" height="{H}" fill="{PANEL}"/><rect width="{W}" height="{H}" fill="url(#dots)"/>')
    x0 = 80
    # wordmark
    out.append(f'<rect x="{x0}" y="86" width="44" height="44" rx="10" fill="{TILE}" stroke="{NODE_EDGE}"/>')
    out.append(icon("network", x0 + 10, 98, 24, GREEN))
    out.append(f'<text x="{x0 + 60}" y="117" class="s" font-size="26" font-weight="700" fill="{TEXT}">loadbearer</text>')
    # tagline
    for k, line in enumerate(["Turn the computers", "you already own", "into one big one."]):
        fill = GREEN if k == 2 else TEXT
        out.append(f'<text x="{x0 - 3}" y="{222 + k * 66}" class="s" font-size="56" font-weight="800" letter-spacing="-1.2" fill="{fill}">{line}</text>')
    out.append(f'<text x="{x0}" y="402" class="s" font-size="21" fill="{MUTED}">Jobs go over SSH to whichever machine</text>')
    out.append(f'<text x="{x0}" y="432" class="s" font-size="21" fill="{MUTED}">has free CPU or GPU.</text>')
    # the command
    fx, fy, fw, fh = x0, 486, 330, 52
    out.append(f'<rect x="{fx}" y="{fy}" width="{fw}" height="{fh}" rx="12" fill="{FIELD}" stroke="{NODE_EDGE_HI}"/>')
    out.append(f'<text x="{fx + 20}" y="{fy + 33}" class="m" font-size="18" fill="{BODY}"><tspan fill="{GREEN}">$</tspan> lb shard -n 40 -- ./sim</text>')

    # machines: name, icon, kind, cores, busy elsewhere, jobs, kept free, GPU
    mx, mw, mh, gap = 740, 460, 100, 22
    machines = [
        ("server", "server", "Linux server", 8, 0, 7, 1, None),
        ("desktop", "monitor", "Windows PC", 16, 1, 15, 0, "RTX 2070 SUPER"),
        ("laptop", "laptop", "Windows laptop", 22, 3, 18, 0, "RTX 4050 Laptop"),
    ]
    top = 186  # roughly level with the tagline and the command
    ox, oy = fx + fw, fy + fh / 2
    edges, labels, nodes = [], [], []
    for i, (name, ic, kind, cores, ext, jobs, res, gpu) in enumerate(machines):
        y = top + i * (mh + gap)
        cy = y + mh / 2
        p = f"M{ox} {oy} C {ox + 140} {oy}, {mx - 200} {cy}, {mx - 60} {cy} L{mx} {cy}"
        edges.append(f'<path d="{p}" fill="none" stroke="{GREEN}" stroke-width="2.5"/>')
        labels.append(pill_label(mx - 58, cy, f"{jobs} jobs"))
        n = [f'<rect x="{mx}" y="{y}" width="{mw}" height="{mh}" rx="14" fill="{NODE}" stroke="{NODE_EDGE}"/>']
        n.append(tile(mx + 18, y + 22, ic, GREEN, 36))
        n.append(f'<text x="{mx + 70}" y="{y + 40}" class="s" font-size="19" font-weight="700" fill="{TEXT}">{name}</text>')
        n.append(f'<text x="{mx + 70}" y="{y + 64}" class="s" font-size="15" fill="{MUTED}">{kind}</text>')
        n.append(f'<text x="{mx + 70}" y="{y + 84}" class="s" font-size="14" fill="{DIM}">{cores} cores</text>')
        cols, cell, cg = 11, 13, 4
        gx = mx + mw - 20 - (cols * (cell + cg) - cg)
        rows = (cores + cols - 1) // cols
        block = rows * (cell + cg) - cg + (28 if gpu else 0)
        gy = y + (mh - block) / 2
        for c in range(cores):
            r = f'x="{gx + (c % cols) * (cell + cg)}" y="{gy + (c // cols) * (cell + cg)}" width="{cell}" height="{cell}" rx="3"'
            fill = ORANGE if c < ext else GREEN if c < ext + jobs else "url(#hatch)" if c >= cores - res else IDLE
            n.append(f'<rect {r} fill="{fill}"/>')
        if gpu:
            bw = cols * (cell + cg) - cg
            by = gy + block - 22
            n.append(f'<rect x="{gx}" y="{by}" width="{bw}" height="22" rx="4" fill="{IDLE}"/>'
                     f'<text x="{gx + 9}" y="{by + 15.5}" class="s" font-size="13" font-weight="600" fill="{MUTED}">GPU · {esc(gpu)}</text>')
        nodes.append("".join(n))
    out += edges + labels + nodes
    out.append("</svg>")
    return "\n".join(out)


for name, fn in [("hero", hero), ("how-it-works", how), ("terminal", terminal), ("social", social)]:
    with open(f"{OUT}/{name}.svg", "w") as f:
        f.write(fn())
