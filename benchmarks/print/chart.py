"""Draw docs/speed-light.svg and docs/speed-dark.svg from results/benchmarks.csv."""
import csv
from pathlib import Path

HERE = Path(__file__).resolve().parent
DOCS = HERE.parents[1] / 'docs'
THEMES = {
    'light': dict(ink='#1f2328', soft='#59636e', ours='#008f7a', theirs='#b3bac3', line='#d1d9e0'),
    'dark': dict(ink='#f0f6fc', soft='#9198a1', ours='#1fc7ab', theirs='#565f6b', line='#3d444d'),
}
LEFT, LENGTH, THINNEST = 112, 560, 2

rows = list(csv.DictReader((HERE / 'results/benchmarks.csv').open()))
times = {}
for row in rows:
    key = (int(row['pages']), row['document'].replace(' rows', 's').replace('Paper & Co. invoice', 'Invoice'))
    times.setdefault(key, {})[row['engine']] = float(row['median_ms'])
longest = max(t['chrome'] for t in times.values())


def ms(value):
    return f'{value:.3f} ms' if value < 1 else f'{value:.2f} ms' if value < 100 else f'{value:.0f} ms'


def bar(y, width, fill):
    width = max(width, THINNEST)
    r = min(4, width / 2)
    return (f'<path fill="{fill}" d="M{LEFT} {y}h{width - r:.2f}a{r:.2f} {r:.2f} 0 0 1 {r:.2f} {r:.2f}'
            f'v{18 - 2 * r:.2f}a{r:.2f} {r:.2f} 0 0 1 -{r:.2f} {r:.2f}H{LEFT}z"/>')


for name, c in THEMES.items():
    out, y = [], 30
    out.append(f'<text x="0" y="18" font-size="17" font-weight="600" fill="{c["ink"]}">'
               'Time to turn HTML into a PDF</text>')
    out.append(f'<text x="800" y="18" text-anchor="end" font-size="13" fill="{c["soft"]}">Shorter is better</text>')
    for (pages, title), t in times.items():
        y += 30
        out.append(f'<text x="0" y="{y}" font-size="14" font-weight="600" fill="{c["ink"]}">{title}'
                   f'<tspan dx="8" font-weight="400" fill="{c["soft"]}">{pages} page{"s" * (pages > 1)}</tspan></text>')
        out.append(f'<text x="800" y="{y}" text-anchor="end" font-size="14" font-weight="600" fill="{c["ink"]}">'
                   f'{t["chrome"] / t["foliwarp"]:.0f}× faster</text>')
        y += 12
        top = y
        for label, engine, fill in (('Foliwarp', 'foliwarp', c['ours']), ('Chrome 159', 'chrome', c['theirs'])):
            width = LENGTH * t[engine] / longest
            out.append(f'<text x="{LEFT - 12}" y="{y + 14}" text-anchor="end" font-size="13" fill="{c["soft"]}">{label}</text>')
            out.append(bar(y, width, fill))
            out.append(f'<text x="{LEFT + max(width, THINNEST) + 8:.1f}" y="{y + 14}" font-size="13" fill="{c["ink"]}">'
                       f'{ms(t[engine])}</text>')
            y += 24
        out.append(f'<path d="M{LEFT - .5} {top - 4}V{y - 2}" stroke="{c["line"]}"/>')
    svg = (f'<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 800 {y + 4}" width="800" height="{y + 4}" '
           'font-family="-apple-system,BlinkMacSystemFont,\'Segoe UI\',\'Noto Sans\',Helvetica,Arial,sans-serif">'
           + '\n'.join([''] + out) + '\n</svg>\n')
    (DOCS / f'speed-{name}.svg').write_text(svg)
