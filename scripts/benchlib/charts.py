"""SVG charts, standard library only. One colour per database, the same in every
chart, and every mark is also a number in summary.md."""

import math
from html import escape

# Fixed slots of a palette checked for colour blindness; colour follows the
# database, whatever subset is drawn.
COLOURS = {"estrato": "#2a78d6", "redis": "#f47230", "kvrocks": "#00b894", "pebble": "#f2a600"}
INK, MUTED, GRID = "#191919", "#666666", "#e6e6e6"
WIDTH = 760


def svg(height, title, body):
    return "\n".join([
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{WIDTH}" height="{height}" '
        f'viewBox="0 0 {WIDTH} {height}" font-family="sans-serif" font-size="12" fill="{INK}">',
        f'<rect width="{WIDTH}" height="{height}" fill="#ffffff"/>',
        f'<text x="12" y="22" font-size="15" font-weight="bold">{escape(title)}</text>',
        *body,
        "</svg>\n",
    ])


def legend(names, y=40):
    out, x = [], 12
    for name in names:
        out.append(f'<rect x="{x}" y="{y - 9}" width="10" height="10" rx="2" fill="{COLOURS[name]}"/>')
        out.append(f'<text x="{x + 15}" y="{y}" fill="{MUTED}">{name}</text>')
        x += 30 + 7 * len(name)
    return out


def short(value):
    if value >= 1_000_000:
        return f"{value / 1_000_000:.3g}M"
    if value >= 10_000:
        return f"{value / 1_000:.3g}k"
    return f"{value:,.0f}" if value >= 100 else f"{value:.3g}"


def bars(title, values):
    """Horizontal bars grouped by scenario. `values` maps a group to
    {database: (median, low, high)}; a thin line spans minimum to maximum."""
    names = [n for n in COLOURS if any(n in group for group in values.values())]
    left, room, row = 190, WIDTH - 190 - 70, 18
    top = max((high for group in values.values() for _, _, high in group.values()), default=1) or 1
    body, y = legend(names), 56
    for label, group in values.items():
        body.append(f'<text x="{left - 8}" y="{y + 13}" text-anchor="end">{escape(label)}</text>')
        for name in names:
            if name not in group:
                continue
            median, low, high = group[name]
            end = left + room * median / top
            body += [
                f'<rect x="{left}" y="{y}" width="{max(1, end - left):.1f}" height="{row - 2}" '
                f'rx="3" fill="{COLOURS[name]}"><title>{name}: {median:,.2f}</title></rect>',
                f'<line x1="{left + room * low / top:.1f}" x2="{left + room * high / top:.1f}" '
                f'y1="{y + 8}" y2="{y + 8}" stroke="{INK}"/>',
                f'<text x="{left + room * high / top + 6:.1f}" y="{y + 12}" font-size="11">'
                f"{short(median)}</text>",
            ]
            y += row
        y += 10
    return svg(y + 6, title, body)


def lines(title, x_label, y_label, series, *, ticks=None, log_y=False, deaths=()):
    """`series` maps a database to [(x, y)]. With `ticks`, x is a position in
    that list of labels. `deaths` are (database, x) where the server died."""
    names = [n for n in COLOURS if n in series or any(n == d for d, _ in deaths)]
    left, right, top, bottom = 64, WIDTH - 90, 64, 320
    points = [p for name in series for p in series[name]]
    xs = [x for x, _ in points] + [x for _, x in deaths]
    if ticks:
        low_x, high_x = 0, max(1, len(ticks) - 1)
    else:
        low_x, high_x = 0, max(xs, default=1) or 1
    high_y = max((y for _, y in points), default=1) or 1
    low_y = max(1, min((y for _, y in points), default=1)) if log_y else 0
    if log_y:
        low_y, high_y = 10 ** math.floor(math.log10(low_y)), 10 ** math.ceil(math.log10(high_y + 1))

    def px(x):
        return left + (right - left) * (x - low_x) / (high_x - low_x)

    def py(y):
        if log_y:
            part = (math.log10(max(y, low_y)) - math.log10(low_y)) / math.log10(high_y / low_y)
        else:
            part = y / high_y
        return bottom - (bottom - top) * part

    body = legend(names)
    if log_y:
        y_ticks = [low_y * 10**i for i in range(round(math.log10(high_y / low_y)) + 1)]
    else:
        y_ticks = [high_y * i / 4 for i in range(5)]
    for value in y_ticks:
        body.append(f'<line x1="{left}" x2="{right}" y1="{py(value):.1f}" y2="{py(value):.1f}" stroke="{GRID}"/>')
        body.append(f'<text x="{left - 8}" y="{py(value) + 4:.1f}" text-anchor="end" fill="{MUTED}">{short(value)}</text>')
    x_ticks = list(enumerate(ticks)) if ticks else [(high_x * i / 4, short(high_x * i / 4)) for i in range(5)]
    for x, label in x_ticks:
        body.append(f'<text x="{px(x):.1f}" y="{bottom + 18}" text-anchor="middle" fill="{MUTED}">{escape(str(label))}</text>')
    body.append(f'<text x="{(left + right) / 2}" y="{bottom + 38}" text-anchor="middle" fill="{MUTED}">{escape(x_label)}</text>')
    body.append(f'<text x="14" y="{(top + bottom) / 2}" transform="rotate(-90 14 {(top + bottom) / 2})" '
                f'text-anchor="middle" fill="{MUTED}">{escape(y_label)}</text>')

    ends = []
    for name in names:
        ordered = sorted(series.get(name, []))
        if not ordered:
            continue
        path = " ".join(f"{px(x):.1f},{py(y):.1f}" for x, y in ordered)
        body.append(f'<polyline points="{path}" fill="none" stroke="{COLOURS[name]}" stroke-width="2"/>')
        if len(ordered) <= 40:
            body += [f'<circle cx="{px(x):.1f}" cy="{py(y):.1f}" r="4" fill="{COLOURS[name]}" '
                     f'stroke="#ffffff" stroke-width="2"><title>{name}: {y:,.0f}</title></circle>'
                     for x, y in ordered]
        ends.append([py(ordered[-1][1]), px(ordered[-1][0]), name, ordered[-1][1]])
    # Labels at the line ends, pushed apart when the lines finish together.
    previous = -100
    for y, x, name, value in sorted(ends):
        previous = max(y, previous + 13)
        # On a log scale the bare number reads as the wrong unit.
        label = name if log_y else f"{name} {short(value)}"
        body.append(f'<text x="{x + 8:.1f}" y="{previous + 4:.1f}" font-size="11">{label}</text>')
    for index, (name, x) in enumerate(deaths):
        y = bottom - 6 - 14 * sum(1 for _, other in deaths[:index] if other == x)
        body.append(f'<text x="{px(x):.1f}" y="{y}" text-anchor="middle" font-size="11" '
                    f'fill="{COLOURS[name]}">&#10005; {name} died</text>')
    return svg(bottom + 50, title, body)
