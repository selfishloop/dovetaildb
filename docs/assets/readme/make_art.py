"""Writes the animated images of the README. Run it after changing the numbers: python docs/assets/readme/make_art.py

Without animation, or if the reader wants less motion, every image shows its last state.
"""
from pathlib import Path

HERE = Path(__file__).parent
SANS = "'Segoe UI', -apple-system, 'Helvetica Neue', Helvetica, Arial, sans-serif"
MONO = "ui-monospace, 'Cascadia Code', SFMono-Regular, Consolas, Menlo, monospace"

# docs/validation/V0_2_0_COMPARISON.md: Linux, 4 vCPUs, 1M rows, medians
FACTS = [("2.5×", "reads per second", "of PostgreSQL 18"), ("7×", "durable writes per", "second of SQLite"), ("⅓", "of the disk space", "of PostgreSQL 18")]
FACTS_TEXT = "On Linux it reads 2.5 times as many rows by key per second as PostgreSQL 18, writes 7 times as many durable transactions per second as SQLite, and needs a third of the disk space of PostgreSQL 18."
# name, unit, ours, theirs, whether more is better
SERVER = [
    ("Reads by key", "per second", 106131, 42693, True),
    ("Updates", "per second", 32417, 19064, True),
    ("Transactions", "per second", 17273, 8109, True),
    ("Join of 3 tables", "ms", 206, 295, False),
    ("EXISTS", "ms", 8.8, 9.7, False),
    ("Peak RAM", "MiB", 72, 200, False),
    ("Disk", "MiB", 36, 106, False),
]
EMBEDDED = [
    ("Reads by key", "per second", 1431402, 338344, True),
    ("Durable writes", "per second", 15215, 2088, True),
    ("Join of 3 tables", "ms", 205, 1064, False),
    ("Load", "ms", 951, 1111, False),
    ("Update of all rows", "ms", 27, 33, False),
    ("Foreign key insert", "ms", 60, 101, False),
    ("CASCADE delete", "ms", 128, 181, False),
    ("Peak RAM, main part", "MB", 81, 85, False),
]
COMMITS = ("15,215", "2,088")  # durable writes per second with 8 connections: ours, SQLite

NAVY, BLUE, SKY, ORANGE, ICE = "#041b3c", "#0050cd", "#00a2e8", "#ff9400", "#eaf2ff"
# The seven parts of the logo, in the coordinates of logo.png: outline, colour, where it comes from
PARTS = [
    ("M47 170H91L78 220H158L144 170H189V342H144L158 292H78L91 342H47Z", "#1b6cf0", (-150, 0)),
    ("M47 60A24 24 0 0 1 71 36H207V86L260 72V121L207 107V157H129L142 209H93L107 157H47Z", ICE, (-60, -130)),
    ("M107 354L93 303H142L129 354H189V390L136 376V455L189 441V476H71A24 24 0 0 1 47 452V354Z", ICE, (-60, 130)),
    ("M219 36H245A220 220 0 0 1 394 94L358 130L404 160L368 193L342 145L307 178A98.5 98.5 0 0 0 245 157H219V122L272 136V57L219 71Z", SKY, (60, -140)),
    ("M354 447A220 220 0 0 1 245 476H201V426L148 440V391L201 406V354H245A98.5 98.5 0 0 0 294 341L310 370L258 382L294 452L335 415Z", ORANGE, (40, 140)),
    ("M403 103A220 220 0 0 1 464 278L414 270L417 325L369 314L393 267L343 258A98.5 98.5 0 0 0 316 187L340 164L364 212L423 159L377 129Z", "#1b6cf0", (150, -50)),
    ("M462 289A220 220 0 0 1 365 440L338 396L298 433L275 390L328 378L304 335A98.5 98.5 0 0 0 342 271L376 276L352 322L430 340L426 284Z", ORANGE, (140, 90)),
]


def esc(s):
    return s.replace("&", "&amp;").replace("<", "&lt;").replace(">", "&gt;")


def text(x, y, s, size, fill, weight=400, font=SANS, extra=""):
    return f'<text x="{x}" y="{y}" font-family="{font}" font-size="{size}" font-weight="{weight}" fill="{fill}" {extra}>{esc(s)}</text>'


def svg(name, w, h, title, style, body):
    style += "text{font-variant-ligatures:none}@media (prefers-reduced-motion:reduce){*{animation:none!important}}"
    out = f'<svg xmlns="http://www.w3.org/2000/svg" width="{w}" height="{h}" viewBox="0 0 {w} {h}" role="img" aria-labelledby="t">\n<title id="t">{esc(title)}</title>\n<style>{style}</style>\n{body}\n</svg>\n'
    (HERE / name).write_text(out, encoding="utf-8", newline="\n")


def hero():
    style, logo = "", ""
    for i, (path, colour, (dx, dy)) in enumerate(PARTS):
        # Comes in once, and is loosened a little from time to time.
        style += f"@keyframes in{i}{{from{{transform:translate({dx}px,{dy}px);opacity:0}}60%{{opacity:1}}to{{transform:none}}}}"
        style += f"@keyframes loose{i}{{0%,7%,100%{{transform:none}}3%{{transform:translate({dx / 7:.0f}px,{dy / 7:.0f}px)}}}}"
        style += f".in{i}{{animation:in{i} .8s cubic-bezier(.2,.9,.25,1.12) {0.15 + i * 0.16:.2f}s backwards}}.loose{i}{{animation:loose{i} 12s ease-in-out 12s infinite}}"
        logo += f'<g class="in{i}"><path class="loose{i}" d="{path}" fill="{colour}"/></g>\n'
    lines = [
        [("SELECT ", "#7cc4ff"), ("name, doc ->> ", ICE), ("'city'", "#ffc46b"), (" AS ", "#7cc4ff"), ("city", ICE)],
        [("FROM ", "#7cc4ff"), ("customers", ICE)],
        [("WHERE ", "#7cc4ff"), ("doc @> ", ICE), ("'{\"vip\": true}'", "#ffc46b"), (";", ICE)],
    ]
    # Every 12 s the statement is typed and its rows appear. 8.43 is the width of a letter.
    style += "@keyframes row{0%,34%{opacity:0;transform:translateY(5px)}37%,95%{opacity:1;transform:none}98%,100%{opacity:0}}"
    body, at = "", 5
    for i, parts in enumerate(lines):
        n = sum(len(s) for s, _ in parts)
        end = at + n * 0.32
        width = n * 8.6 + 4
        style += f"@keyframes type{i}{{0%,{at:.1f}%{{width:0;animation-timing-function:steps({n})}}{end:.1f}%,96%{{width:{width:.0f}px}}97%,100%{{width:0}}}}.type{i}{{animation:type{i} 12s infinite}}"
        at = end + 1
        y = 146 + i * 24
        spans = "".join(f'<tspan fill="{c}">{esc(s)}</tspan>' for s, c in parts)
        body += f'<clipPath id="c{i}"><rect class="type{i}" x="850" y="{y - 18}" width="{width:.0f}" height="26"/></clipPath><text x="850" y="{y}" font-family="{MONO}" font-size="14" textLength="{n * 8.43:.0f}" xml:space="preserve" clip-path="url(#c{i})">{spans}</text>\n'
    rows = [("name", "city", "#8fb2dc"), ("Ayşe", "İstanbul", ICE), ("Jonas", "Berlin", ICE), ("Mei", "Taipei", ICE)]
    for i, (a, b, c) in enumerate(rows):
        y = 238 + i * 24
        style += f".row{i}{{animation:row 12s {i * 0.12:.2f}s infinite backwards}}"
        body += f'<g class="row{i}">' + text(850, y, a, 14, c, font=MONO) + text(1000, y, b, 14, c, font=MONO) + "</g>\n"
    body += '<path class="row0" d="M850 247H1206" stroke="#8fb2dc" stroke-opacity=".35"/>\n'
    facts = ""
    for i, (big, a, b) in enumerate(FACTS):
        x = 372 + i * 146
        style += f".fact{i}{{animation:fact .6s {1.5 + i * 0.18:.2f}s ease-out backwards}}"
        facts += f'<g class="fact{i}">' + text(x, 322, big, 40, "#ffb03b", 700) + text(x, 348, a, 14, ICE) + text(x, 367, b, 14, ICE) + "</g>\n"
    style += "@keyframes fact{from{opacity:0;transform:translateY(10px)}}"
    svg("hero.svg", 1280, 440, "DovetailDB: an embedded SQL database written in Rust. " + FACTS_TEXT, style, f"""<defs><linearGradient id="bg" x1="0" y1="0" x2="1" y2="1"><stop offset="0" stop-color="#03142e"/><stop offset="1" stop-color="#083a86"/></linearGradient><clipPath id="edge"><rect width="1280" height="440" rx="18"/></clipPath></defs>
<g clip-path="url(#edge)"><rect width="1280" height="440" fill="url(#bg)"/>
<g transform="translate(18 44) scale(.68)">
{logo}</g>
{text(369, 134, "DovetailDB", 66, "#ffffff", 700, extra='letter-spacing="-1.5"')}
{text(372, 186, "An embedded SQL database in Rust.", 22, ICE, 600)}
{text(372, 216, "PostgreSQL's dialect, one file,", 22, ICE)}
{text(372, 246, "no dependencies.", 22, ICE)}
{facts}<rect x="826" y="76" width="404" height="288" rx="14" fill="#020d20"/>
<rect x="826.5" y="76.5" width="403" height="287" rx="13.5" fill="none" stroke="#7cc4ff" stroke-opacity=".28"/>
{text(850, 108, "app.dtdb", 13, "#8fb2dc", font=MONO)}
{body}<g class="row3">{text(850, 344, "3 rows", 13, "#8fb2dc", font=MONO)}</g>
</g>""")


THEMES = {
    "light": dict(ink="#0a2240", soft="#52657d", line="#d5dee9", ours=BLUE, theirs="#a9b8ca", hot="#d97700"),
    "dark": dict(ink="#e8f0fb", soft="#93a6bf", line="#2a394d", ours="#2f8bff", theirs="#54677f", hot=ORANGE),
}


def number(n):
    return f"{n:,}"


def bars(file, theme, c, data, rival, where):
    w, step = 920, 58
    style = "@keyframes grow{from{transform:scaleX(0)}}@keyframes show{from{opacity:0}}rect{transform-box:fill-box;transform-origin:left}"
    body = f'<rect x="0" y="6" width="14" height="14" rx="3" fill="{c["ours"]}"/>' + text(22, 18, "DovetailDB", 15, c["ink"], 600)
    body += f'<rect x="124" y="6" width="14" height="14" rx="3" fill="{c["theirs"]}"/>' + text(146, 18, rival, 15, c["ink"], 600)
    body += text(w, 18, f"{where} on Linux, 4 vCPUs, 1M rows", 14, c["soft"], extra='text-anchor="end"') + "\n"
    for i, (name, unit, ours, theirs, more) in enumerate(data):
        y = 48 + i * step
        body += text(0, y + 17, name, 16, c["ink"], 600) + text(0, y + 36, unit + (", more is better" if more else ", less is better"), 13, c["soft"])
        for j, (value, other, colour) in enumerate([(ours, theirs, c["ours"]), (theirs, ours, c["theirs"])]):
            length = 560 * value / max(value, other)
            better = value > other if more else value < other
            delay = i * 0.12 + j * 0.06
            top = y + j * 21
            body += f'<rect x="200" y="{top}" width="{length:.0f}" height="18" rx="3" fill="{colour}" style="animation:grow 1.1s {delay:.2f}s cubic-bezier(.2,.8,.2,1) backwards"/>'
            body += text(f"{208 + length:.0f}", top + 14, number(value), 14, c["ink"] if better else c["soft"], 700 if better else 400, extra=f'style="animation:show .4s {delay + 0.8:.2f}s backwards"')
        body += "\n"
    told = "; ".join(f"{n} ({u}): {number(a)} against {number(b)}" for n, u, a, b, _ in data)
    svg(f"{file}-{theme}.svg", w, 48 + len(data) * step, f"DovetailDB against {rival}, {where} on Linux. " + told, style, body)


def commits(theme, c):
    """Eight connections share one write and one sync."""
    w, h, cycle = 920, 250, 5
    mid, style, body = 125, "", ""
    for i in range(8):
        y = 27 + i * 28
        out = i * 0.9
        style += f"@keyframes go{i}{{0%,{out:.1f}%{{transform:none;opacity:0}}{out + 3:.1f}%{{opacity:1}}{out + 22:.1f}%,46%{{transform:translate(296px,{(mid - y) * 0.62:.0f}px);opacity:1}}50%,100%{{transform:translate(340px,{(mid - y) * 0.62:.0f}px);opacity:0}}}}"
        style += f"@keyframes ok{i}{{0%,{66 + i * 0.8:.1f}%{{opacity:.25}}{69 + i * 0.8:.1f}%,94%{{opacity:1}}100%{{opacity:.25}}}}"
        style += f".go{i}{{animation:go{i} {cycle}s infinite}}.ok{i}{{animation:ok{i} {cycle}s infinite}}"
        body += text(0, y + 5, f"connection {i + 1}", 14, c["soft"]) + f'<path d="M104 {y}H142L396 {mid + (y - mid) * 0.38:.0f}" fill="none" stroke="{c["line"]}" stroke-width="2"/>'
        body += f'<rect class="go{i}" x="112" y="{y - 7}" width="22" height="14" rx="3" fill="{c["ours"]}"/>'
        body += f'<path class="ok{i}" d="M790 {y}l5 5l10 -11" fill="none" stroke="{c["hot"]}" stroke-width="3"/>' + text(816, y + 5, "committed", 14, c["ink"], extra=f'class="ok{i}"') + "\n"
    style += f"@keyframes sync{{0%,48%{{transform:scaleX(0)}}64%,94%{{transform:scaleX(1)}}100%{{transform:scaleX(0)}}}}.sync{{transform-box:fill-box;transform-origin:left;animation:sync {cycle}s infinite}}"
    body += f'<rect x="430" y="60" width="220" height="130" rx="12" fill="none" stroke="{c["ink"]}" stroke-width="2"/>'
    body += text(540, 98, "one write to the log", 16, c["ink"], 600, extra='text-anchor="middle"') + text(540, 120, "one sync of the disk", 16, c["ink"], 600, extra='text-anchor="middle"')
    body += f'<rect x="450" y="142" width="180" height="22" rx="4" fill="{c["line"]}"/><rect class="sync" x="450" y="142" width="180" height="22" rx="4" fill="{c["hot"]}"/>'
    body += text(540, 216, f"{COMMITS[0]} durable writes per second", 15, c["ink"], 600, extra='text-anchor="middle"') + text(540, 236, f"SQLite: {COMMITS[1]}", 14, c["soft"], extra='text-anchor="middle"')
    svg(f"commits-{theme}.svg", w, h, "Commits of eight connections that arrive together share one write to the log and one sync of the disk. " + f"Durable writes per second with 8 connections on Linux: DovetailDB {COMMITS[0]}, SQLite {COMMITS[1]}.", style, body)


hero()
for name, colours in THEMES.items():
    bars("server", name, colours, SERVER, "PostgreSQL 18", "server")
    bars("embedded", name, colours, EMBEDDED, "SQLite", "embedded")
    commits(name, colours)
