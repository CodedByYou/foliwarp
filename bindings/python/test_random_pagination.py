"""Run fixed and freshly seeded pagination cases in memory.

With PyMuPDF installed, run from bindings/python with FOLIWARP_LIBRARY and
FOLIWARP_PREVIOUS_LIBRARY pointing at local native builds. Both processes
should see the same system fonts (the original run used Arial).
Set FOLIWARP_SEED to the integer from a failed run to replay its cases.
"""

import json
import os
from pathlib import Path
import random
import re
import secrets
import subprocess
import sys
import unittest

import foliwarp


VOCABULARY = ("tanker inspector station loading record signed valve pressure "
              "number driver gate sealed report volume meter").split()
PREFIX = """<!DOCTYPE html><html><head><meta charset=utf-8><style>@page{size:A4;margin:12mm}body{margin:0;font:13px/1.4 Arial}table{width:100%;border-collapse:collapse}td,th{border:1px solid #888;padding:4px;vertical-align:top}</style></head><body>"""
NUMBER = re.compile(r"(?<=[a-z])\d+")


class Document:
    # Keep random calls in seed order, including footers written after
    # the body and introductory paragraphs generated after the columns.
    def __init__(self, seed):
        self.rng = random.Random(seed)
        self.count = 0

    def words(self, count):
        result = []
        for _ in range(count):
            self.count += 1
            result.append(f"{self.rng.choice(VOCABULARY)}{self.count}")
        return " ".join(result)

    def cell(self):
        r = self.rng
        x = r.random()
        if x < .6:
            return self.words(r.randint(1, 14))
        if x < .8:
            return self.words(r.randint(15, 60))
        if x < .88:
            return "".join(f"<p>{self.words(r.randint(3, 25))}</p>" for _ in range(r.randint(1, 4)))
        if x < .94:
            items = "".join(f"<li>{self.words(r.randint(2, 9))}</li>" for _ in range(r.randint(2, 6)))
            return f"<ul>{items}</ul>"
        return self.words(r.choice((250, 700, 1300)))

    def table(self):
        r = self.rng
        cols = r.randint(2, 5)
        head = foot = ""
        if r.random() < .6:
            head = "<thead><tr>" + "".join(f"<th>{self.words(1)}</th>" for _ in range(cols)) + "</tr></thead>"
        if r.random() < .25:
            foot = "<tfoot><tr>" + "".join(f"<td>{self.words(1)}</td>" for _ in range(cols)) + "</tr></tfoot>"
        early = r.random() < .5
        rows = []
        length = r.randint(8, 45)
        while len(rows) < length:
            if r.random() < .3:
                span = min(r.choice((2, 3, 5, 9, 20, 40)), length - len(rows))
                label = f"<td rowspan={span}>{self.words(r.choice((1, 2, 30)))}</td>"
                for i in range(span):
                    cells = "".join(f"<td>{self.cell()}</td>" for _ in range(cols - 1))
                    rows.append("<tr>" + (label if i == 0 else "") + cells + "</tr>")
            elif r.random() < .12:
                rows.append(f"<tr><td colspan={cols}>{self.cell()}</td></tr>")
            else:
                rows.append("<tr>" + "".join(f"<td>{self.cell()}</td>" for _ in range(cols)) + "</tr>")
        body = "<tbody>" + "".join(rows) + "</tbody>"
        return "<table>" + head + (foot + body if early else body + foot) + "</table>"

    def block(self, depth=0):
        r = self.rng
        x = r.random()
        if x < .45:
            return f"<p>{self.words(r.randint(5, 90))}</p>"
        if x < .55:
            return f"<h3>{self.words(r.randint(1, 6))}</h3>"
        if x < .67:
            items = "".join(f"<li>{self.words(r.randint(3, 30))}</li>" for _ in range(r.choice((3, 8, 40))))
            return f"<ul>{items}</ul>"
        if x < .77:
            return f'<div style="border:1px solid #888;padding:5px">{self.words(r.choice((20, 80, 500)))}</div>'
        if x < .85 and depth < 2:
            return "<div>" + "".join(self.block(depth + 1) for _ in range(r.randint(2, 8))) + "</div>"
        if x < .92:
            return f'<div style="break-inside:avoid;background:#eee">{self.words(r.randint(10, 90))}</div>'
        rows = "".join(f"<tr><td>{self.words(2)}</td><td>{self.words(r.randint(3, 14))}</td></tr>"
                       for _ in range(r.choice((3, 9, 50))))
        return f"<table>{rows}</table>"

    def columns(self):
        r = self.rng
        style = r.choice(("column-count:2", "column-count:3", "column-width:200px",
                          "column-count:2;column-gap:30px;column-rule:1px solid #c00",
                          "column-count:2;column-fill:auto"))
        body = "".join(self.block() for _ in range(r.randint(6, 45)))
        if r.random() < .15:
            body += f'<h2 style="column-span:all">{self.words(4)}</h2>'
            body += "".join(self.block() for _ in range(r.randint(3, 20)))
        body = f'<div style="{style}">{body}</div>'
        wrapper = r.random()
        if wrapper < .35:
            body = f"<main>{body}</main>"
        elif wrapper < .5:
            body = f'<div style="padding:8px"><section>{body}</section></div>'
        intro = "".join(f"<p>{self.words(r.randint(5, 60))}</p>" for _ in range(r.randint(0, 6)))
        return intro + body + f"<p>{self.words(6)}</p>"


def documents(seed):
    for kind, fixed_seed in (("table", 1000), ("cols", 5000)):
        for index in range(90):
            doc = Document(fixed_seed + index)
            body = doc.table() if kind == "table" else doc.columns()
            yield f"{kind}-{index:03}", PREFIX + body + "</body></html>", doc.count

    # A later column below a spanner has insufficient space for a
    # multi-line table row. Keep this once-random failure permanently.
    yield prefixed(160199645304490, "cols", "h1")
    # The preliminary column layout split a nested paragraph wrapper.
    yield prefixed(9828477966902, "cols", "h1")
    for index in range(180):
        kind = "table" if index < 90 else "cols"
        yield prefixed(seed + index, kind, "p" if index % 2 else "h1")


def prefixed(seed, kind, tag):
    doc = Document(seed)
    title = doc.words(3 if tag == "h1" else doc.rng.randint(1, 48))
    body = doc.table() if kind == "table" else doc.columns()
    html = f"{PREFIX}<{tag}>{title}</{tag}>{body}</body></html>"
    return f"{tag}-{kind}-{seed}", html, doc.count


def varied_documents(seed):
    """Exercise ordinary rows, spanning groups and column siblings independently."""
    for index in range(64):
        doc = Document(seed + index)
        r = doc.rng
        size = r.choice(("A4", "A5", "A4 landscape", "Letter", "Legal"))
        top, side, bottom = (r.randint(24, 66) for _ in range(3))
        font = r.choice(("11px/1.3", "10pt/1.2", "14px/1.6", "15px/normal"))
        edge = r.choice(("collapse", "separate;border-spacing:3px 2px"))
        padding = r.choice(("2px", "3px 6px 9px", ".4em"))
        border = r.choice(("0", "1px solid", "0.5pt solid", "2px solid"))
        align = r.choice(("top", "middle", "bottom"))
        limits = f"orphans:{r.randint(1, 3)};widows:{r.randint(1, 3)}"
        avoid = "break-inside:avoid" if r.randrange(3) == 0 else ""
        css = (f"@page{{size:{size};margin:{top}px {side}px {bottom}px}}"
               f"body{{margin:0;font:{font} Arial;{limits}}}"
               f"table{{width:100%;border-collapse:{edge}}}tr{{{avoid}}}"
               f"td,th{{border:{border};padding:{padding};vertical-align:{align}}}")
        mode = index % 4
        rows = []
        # Mode 0 deliberately has no rowspan, footer or oversize cell.
        # A short label and an ordinary wrapped sibling must suffice.
        if mode == 1:
            rows.append(f"<tr><td>{doc.words(1)}</td><td>{doc.words(950)}</td></tr>")
        for _ in range(r.randint(4, 9)):
            span = r.randint(2, 7) if mode == 2 else 1
            label = f"<td rowspan={span}>" if span > 1 else "<td>"
            label += doc.words(r.randint(1, 3)) + "</td>"
            for row in range(span):
                content = doc.words(r.randint(13, 47))
                rows.append(f"<tr>{label if row == 0 else ''}<td>{content}</td></tr>")
        header = "<thead><tr><th>Key</th><th>Details</th></tr></thead>" if mode == 3 else ""
        body = f"<div style='height:{r.randint(40, 320)}px'></div>"
        body += f"<table>{header}<tbody>{''.join(rows)}</tbody></table>"
        if mode in (1, 2):
            cols = "".join(f"<p>{doc.words(r.randint(18, 50))}</p>" for _ in range(8))
            body = f"<main>{body}<section style='columns:2'>{cols}</section></main>"
        yield index, f"<!doctype html><style>{css}</style><body>{body}</body>", doc.count, bottom * .75


def inspect_words(pdf, count, bottom_margin=12 * 72 / 25.4):
    import pymupdf

    seen = set()
    for page in pdf:
        # Compare the approximate baseline rather than the descender box.
        limit = page.rect.height - bottom_margin + 1.5
        active = []
        # Include text beyond the media box so a clipped word cannot pass
        # merely because its ID also occurs in a repeated header.
        words = page.get_text("words", clip=pymupdf.INFINITE_RECT())
        for word in sorted(words, key=lambda w: w[1]):
            numbers = NUMBER.findall(word[4])
            baseline = word[3] - .2 * (word[3] - word[1])
            if numbers and baseline > limit:
                return f"page {page.number + 1} bottom margin {word[4]} at {baseline:.2f} > {limit:.2f} pt"
            if word[0] >= 0 and word[2] <= page.rect.width and word[1] >= 0:
                seen.update(map(int, numbers))
            active = [a for a in active if a[3] > word[1]]
            for other in active:
                if min(word[2], other[2]) > max(word[0], other[0]):
                    return f"page {page.number + 1} overlap {other[:5]} and {word[:5]}"
            active.append(word)
    # Repeated table headers and footers may duplicate IDs.
    missing = set(range(1, count + 1)) - seen
    if missing:
        return f"{len(missing)} missing, first IDs {sorted(missing)[:8]}"
    return None


def baseline(seed):
    import pymupdf

    counts = {}
    with foliwarp.Renderer(library=os.environ["FOLIWARP_PREVIOUS_LIBRARY"]) as renderer:
        for name, html, count in documents(seed):
            with pymupdf.open(stream=renderer.render(html), filetype="pdf") as pdf:
                counts[name] = len(pdf), inspect_words(pdf, count)
    print(json.dumps(counts))


@unittest.skipUnless(os.getenv("FOLIWARP_LIBRARY"), "set native library for pagination")
class FragmentationChecks(unittest.TestCase):
    """Page membership measured with Chrome 159, CSS page size and no browser headers."""

    def setUp(self):
        self.renderer = foliwarp.Renderer(library=os.environ["FOLIWARP_LIBRARY"])
        self.addCleanup(self.renderer.close)

    def check_pages(self, height, body, expected):
        import pymupdf

        html = f"""<!doctype html><style>
            @page {{ size:460px {height}px; margin:0 }}
            body {{ margin:0; font:12px/18px Arial }}
            table {{ width:100%; border-collapse:collapse }}
            td {{ border:1px solid; padding:4px; vertical-align:top }}
            </style>{body}"""
        with pymupdf.open(stream=self.renderer.render(html), filetype="pdf") as pdf:
            self.assertEqual(len(pdf), len(expected))
            for page, words in zip(pdf, expected):
                self.assertCountEqual([word[4] for word in page.get_text("words")], words,
                                      f"page {page.number + 1}")

    def test_varied_styles(self):
        import pymupdf

        seed = int(os.environ["FOLIWARP_SEED"]) if "FOLIWARP_SEED" in os.environ else secrets.randbits(48)
        print(f"Replay varied styles with FOLIWARP_SEED={seed}", file=sys.stderr)
        for index, html, count, margin in varied_documents(seed):
            with self.subTest(seed=seed, index=index):
                with pymupdf.open(stream=self.renderer.render(html), filetype="pdf") as pdf:
                    self.assertIsNone(inspect_words(pdf, count, margin))

    def test_wrapped_cell_before_columns(self):
        import pymupdf

        doc = Document(121)
        text = doc.words(1250)
        body = (f"<main><table><tr><td>Label</td><td>{text}</td></tr></table>"
                f"<div style='columns:2'>{doc.words(80)}</div></main>")
        with pymupdf.open(stream=self.renderer.render(PREFIX + body + "</body></html>"),
                          filetype="pdf") as pdf:
            self.assertGreater(len(pdf), 1)
            self.assertIsNone(inspect_words(pdf, doc.count))

    def test_relative_font_size_at_shaping_boundary(self):
        import pymupdf

        html = ('<!doctype html><style>body{margin:0;font-family:Arial}</style>'
                '<div style="font-size:11px"><span style="font-size:.9em">alpha</span></div>'
                '<div style="font-size:12px"><span style="font-size:.9em">beta</span></div>')
        with pymupdf.open(stream=self.renderer.render(html), filetype="pdf") as pdf:
            sizes = [run["size"] for run in pdf[0].get_texttrace()]
            self.assertEqual(len(sizes), 2)
            for actual, expected in zip(sizes, [7.4175, 8.1]):
                self.assertAlmostEqual(actual, expected, places=4)

    def test_avoided_rowspan_keeps_header(self):
        body = ('<div style="height:92px">intro</div>'
                '<table><thead><tr><td>head</td><td>label</td></tr></thead>'
                '<tbody><tr style="break-inside:avoid"><td rowspan="3">span</td>'
                '<td>a</td></tr><tr><td>b</td></tr><tr><td>c</td></tr></tbody></table>')
        self.check_pages(180, body, [["intro"], ["head", "label", "span", "a", "b", "c"]])

    def test_heading_keeps_row_end_padding(self):
        for y in (89, 91):
            body = (f'<div style="height:{y}px">intro</div>'
                    '<div style="break-after:avoid">title</div>'
                    '<table><thead><tr><td>head</td></tr></thead><tbody>'
                    '<tr><td>a<br>b</td></tr><tr><td>c<br>d</td></tr></tbody></table>')
            expected = ([["intro", "title", "head", "a", "b"], ["head", "c", "d"]]
                        if y == 89 else [["intro"], ["title", "head", "a", "b", "c", "d"]])
            with self.subTest(y=y):
                self.check_pages(180, body, expected)

    def test_header_reserves_only_a_legal_opening(self):
        for remaining, length, chunks in [(75, 5, [2, 3]), (105, 5, [3, 2]),
                                           (45, 18, [0, 8, 8, 2])]:
            with self.subTest(remaining=remaining):
                words = [f"word{i}" for i in range(length)]
                body = (f'<div style="height:{180 - remaining}px"></div>'
                        '<table><thead><tr><td>Head</td></tr></thead><tbody>'
                        f'<tr><td>{"<br>".join(words)}</td></tr></tbody></table>')
                expected = []
                start = 0
                for count in chunks:
                    expected.append(["Head"] + words[start:start + count] if count else [])
                    start += count
                self.check_pages(180, body, expected)

    def test_rowspan_break_avoid_and_inter_row_spacing(self):
        rows = []
        words = []
        for i in range(10):
            label = ""
            if i % 2 == 0:
                label = f'<td rowspan="2">label{i}</td>'
                words.append(f"label{i}")
            rows.append(f"<tr>{label}<td>first{i}<br>last{i}</td></tr>")
            words.extend([f"first{i}", f"last{i}"])
        body = '<div style="height:12px"></div><table>' + "".join(rows) + "</table>"
        self.check_pages(160, "<style>tr{break-inside:avoid}</style>" + body,
                         [words[i:i + 5] for i in range(0, 25, 5)])
        separated = "<style>table{border-collapse:separate;border-spacing:3px 5px}</style>"
        self.check_pages(160, separated + body,
                         [words[:5], words[5:13], words[13:20], words[20:]])

    def test_keep_heading_with_orphans(self):
        # The heading, collapsed gap and three opening lines take 96px.
        lines = [f"a{i}" for i in range(9)]
        for before in (83, 84, 85):
            body = f"""<style>
              body {{ font:12px/20px Arial }}
              h2 {{ font:16px/20px Arial; margin:0 0 16px; break-after:avoid }}
              p {{ margin:0; orphans:3; widows:3 }}
            </style><div style="height:{before}px">start</div>
            <h2>title</h2><p>{"<br>".join(lines)}</p>"""
            with self.subTest(before=before):
                pages = ([["start", "title"] + lines[:3], lines[3:]] if before <= 84
                         else [["start"], ["title"] + lines[:6], lines[6:]])
                self.check_pages(180, body, pages)

    def test_last_track_spacing_between_tables_in_columns(self):
        import pymupdf

        # 2 + 80 + 2 for table one, then 2 + 60 for three more lines.
        for height, left in ((144, 2), (145, 2), (146, 3)):
            tables = "".join("<table><tr><td>" + "<br>".join(
                f"{key}{i}" for i in range(count)) + "</td></tr></table>"
                for key, count in (("a", 4), ("b", 6)))
            html = f"""<!doctype html><style>
              @page {{ size:440px {height}px; margin:0 }}
              body {{ margin:0; font:12px/20px Arial }}
              main {{ columns:2; column-fill:auto }}
              table {{ width:100%; border-spacing:2px }}
              td {{ padding:0; vertical-align:top }}
            </style><main>{tables}</main>"""
            with self.subTest(height=height), pymupdf.open(
                    stream=self.renderer.render(html), filetype="pdf") as pdf:
                self.assertEqual(len(pdf), 1)
                words = pdf[0].get_text("words")
                self.assertCountEqual([w[4] for w in words],
                                      [f"a{i}" for i in range(4)] + [f"b{i}" for i in range(6)])
                self.assertCountEqual([w[4] for w in words if w[0] < pdf[0].rect.width / 2
                                       and w[4].startswith("b")], [f"b{i}" for i in range(left)])

    def test_borderless_cell_uses_line_heights_across_continuations(self):
        # With separate spacing Chrome continues the rowspan and repeats
        # the header while the avoided, oversized body row waits.
        lines = [f"c{i}" for i in range(28)]
        for gap, cuts in ((2, [0, 0, 0, 9, 18, 26, 28]), (0, [10, 20, 28])):
            body = f"""<style>
              @page {{ size:440px 240px; margin:10px }}
              body {{ font:14px/20px Arial }}
              table {{ border-collapse:separate; border-spacing:{gap}px }}
              td {{ border:none; padding:0; vertical-align:bottom }}
              tr {{ break-inside:avoid }}
            </style><table><thead><tr><td>header</td><td>title</td></tr></thead>
            <tbody><tr><td rowspan=5>label</td><td>a0</td></tr><tr><td>b0</td></tr>
            <tr><td>{"<br>".join(lines)}</td></tr><tr><td>four</td></tr>
            <tr><td>five</td></tr></tbody></table>"""
            header = ["header", "title"]
            expected = [header + ["label", "a0", "b0"]]
            for start, end in zip([0] + cuts, cuts):
                expected.append(header + lines[start:end])
            expected[-1].extend(["four", "five"])
            with self.subTest(gap=gap):
                self.check_pages(240, body, expected)

    def test_row_end_padding_moves_both_cells(self):
        # 38px remain for a pair of 18px lines and a 10px end decoration.
        body = ('<style>td{padding:0 4px 10px;border:0}table{border-spacing:0;'
                'border-collapse:separate}</style><div style="height:84px"></div>'
                '<table><tr><td>A</td><td>B</td></tr><tr><td>C<br>D</td>'
                '<td>E<br>F<br>G<br>H</td></tr></table>')
        self.check_pages(150, body, [["A", "B"], list("CDEFGH")])

    def test_last_line_fits_but_bottom_edge_does_not(self):
        # The third four-line row would put only its decoration past the cut.
        lines = [[f"r{i}l{j}" for j in range(4)] for i in range(8)]
        rows = "".join(f"<tr><td>{'<br>'.join(row)}</td></tr>" for row in lines)
        html = f'<table><tr><td rowspan="9">left</td><td>first</td></tr>{rows}</table>'
        self.check_pages(266, html, [["left", "first"] + sum(lines[:2], []),
                                     sum(lines[2:5], []), sum(lines[5:], [])])

    def test_resumed_cell_ends_at_sheet_edge(self):
        first = [f"first{i}" for i in range(19)]
        last = [f"last{i}" for i in range(9)]
        html = (f'<table><tr><td rowspan="2">left</td><td>{"<br>".join(first)}</td></tr>'
                f'<tr><td>{"<br>".join(last)}</td></tr></table>')
        self.check_pages(180, html, [["left"] + first[:9], first[9:], last])

    def test_table_after_exhausted_margin(self):
        items = [f"item{i}" for i in range(20)]
        rows = "".join(f"<tr><td>{word}</td></tr>" for word in items)
        html = f'<div style="height:140px;margin-bottom:15px"></div><table>{rows}</table>'
        self.check_pages(150, html, [[]] + [items[i:i + 5] for i in range(0, 20, 5)])

    def test_footer_repeats_without_header(self):
        items = [f"item{i}" for i in range(17)]
        rows = "".join(f"<tr><td>{word}</td></tr>" for word in items)
        html = f"<table><tfoot><tr><td>end</td></tr></tfoot>{rows}</table>"
        self.check_pages(150, html, [items[i:i + 4] + ["end"] for i in range(0, 17, 4)])

    def test_short_cell_and_collapsed_edge_in_sequential_columns(self):
        # At 180px all six lines of the second row fit in the first
        # column but the collapsed bottom edge does not. At 160px the
        # row fragments inside its text and the whole table fits one sheet.
        first = ["one", "two", "three", "a"]
        middle = ["short", "cell"] + [f"mid{i}" for i in range(6)]
        last = [f"last{i}" for i in range(6)]
        html = ('<div style="columns:2;column-fill:auto"><table>'
                '<tr><td>one<br>two<br>three</td><td>a</td></tr>'
                f'<tr><td>short<br>cell</td><td>{"<br>".join(middle[2:])}</td></tr>'
                f'<tr><td>{"<br>".join(last)}</td><td>end</td></tr></table></div>')
        for height, cut in ((150, 4), (156, 0), (160, 6), (180, 3), (184, 6)):
            with self.subTest(height=height):
                expected = [first + middle + last[:cut] + (["end"] if cut else [])]
                if cut < 6:
                    expected.append(last[cut:] + ([] if cut else ["end"]))
                self.check_pages(height, html, expected)


@unittest.skipUnless(os.getenv("FOLIWARP_PREVIOUS_LIBRARY"), "set baseline library for randomized pagination")
class RandomPagination(unittest.TestCase):
    def test_numbered_words(self):
        import pymupdf

        seed = int(os.environ["FOLIWARP_SEED"]) if "FOLIWARP_SEED" in os.environ else secrets.randbits(48)
        print(f"Replay with FOLIWARP_SEED={seed}", file=sys.stderr, flush=True)
        # Never load two different native builds in one process.
        command = [sys.executable, str(Path(__file__).resolve()), "--baseline", str(seed)]
        previous = json.loads(subprocess.check_output(command))
        with foliwarp.Renderer(library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            for name, html, count in documents(seed):
                with self.subTest(seed=seed, name=name):
                    with pymupdf.open(stream=renderer.render(html), filetype="pdf") as pdf:
                        issue = inspect_words(pdf, count)
                        self.assertIsNone(issue, issue)
                        pages, prior_issue = previous[name]
                        # Never require retaining a shorter, clipped PDF.
                        if len(pdf) > pages and prior_issue:
                            print(f"{name} {pages} -> {len(pdf)} pages, previous {prior_issue}", file=sys.stderr)
                        else:
                            self.assertLessEqual(len(pdf), pages)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--baseline"]:
        baseline(int(sys.argv[2]))
    else:
        unittest.main()
