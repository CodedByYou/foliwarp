import base64
import copy
import os
import shutil
import subprocess
import unittest
from concurrent.futures import ThreadPoolExecutor
from threading import Event
from unittest.mock import patch

import foliwarp


def unpack_dictionaries(pdf):
    """Expose direct and packed objects and check the index of each packed member."""
    import re
    import zlib

    start = int(pdf.rsplit(b"startxref", 1)[1].split()[0])
    if pdf[start:].startswith(b"xref"):
        return pdf

    def stream(at):
        head, data = pdf[at:].split(b"stream\n", 1)
        length = int(re.search(rb"/Length (\d+)", head)[1])
        raw = zlib.decompress(data[:length])
        if b"/Predictor 12" in head:
            columns = int(re.search(rb"/Columns (\d+)", head)[1])
            prior = bytes(columns)
            rows = []
            for pos in range(0, len(raw), columns + 1):
                if raw[pos] != 2:
                    raise AssertionError("expected an Up row")
                row = raw[pos + 1:pos + 1 + columns]
                prior = bytes((a + b) % 256 for a, b in zip(row, prior))
                rows.append(prior)
            raw = b"".join(rows)
        return head, raw

    header, index = stream(start)
    widths = list(map(int, re.search(rb"/W \[([^]]+)\]", header)[1].split()))
    width = sum(widths)
    size = int(re.search(rb"/Size (\d+)", header)[1])
    if b"/Type /XRef" not in header or len(index) != size * width:
        raise AssertionError("bad xref stream")
    refs = []
    for pos in range(0, len(index), width):
        fields = []
        for w in widths:
            fields.append(int.from_bytes(index[pos:pos + w], "big"))
            pos += w
        refs.append(fields)
    result = bytearray(pdf)
    packed = {}
    for num, (kind, offset, slot) in enumerate(refs[1:], 1):
        if kind == 1:
            if slot or not pdf.startswith(f"{num} 0 obj\n".encode(), offset):
                raise AssertionError(f"bad direct offset for {num}")
            continue
        if kind != 2 or refs[offset][0] != 1:
            raise AssertionError(f"bad reference for {num}")
        if offset not in packed:
            h, data = stream(refs[offset][1])
            first = int(re.search(rb"/First (\d+)", h)[1])
            n = int(re.search(rb"/N (\d+)", h)[1])
            pairs = list(map(int, data[:first].split()))
            if len(pairs) != 2 * n or pairs[1] != 0:
                raise AssertionError("bad object stream directory")
            packed[offset] = (pairs + [0, len(data) - first], data[first:])
        pairs, body = packed[offset]
        member, lo, _, hi = pairs[2 * slot:2 * slot + 4]
        if member != num or not 0 <= lo < hi <= len(body):
            raise AssertionError(f"bad index for {num}")
        result.extend(body[lo:hi])
    return bytes(result)


class BindingTests(unittest.TestCase):
    def setUp(self):
        self.renderer = foliwarp.Renderer(os.environ["FOLIWARP_FONT"],
                                         library=os.environ["FOLIWARP_LIBRARY"])
        self.addCleanup(self.renderer.close)

    @unittest.skipUnless(os.environ.get("FOLIWARP_ARABIC_FONT") and shutil.which("pdftotext"),
                         "requires Noto Sans Arabic and Poppler")
    def test_mixed_rtl_source_and_selection_stay_on_their_page(self):
        import json
        from pathlib import Path
        import sys
        from xml.etree import ElementTree

        lines = [
            "الحمد لله رب العالمين", "بِسْمِ اللَّهِ الرَّحْمَٰنِ الرَّحِيمِ",
            "تقارير مالية", "مرحبا بكم", "بسم الله الرحمن الرحيم",
            "سلام عليكم", "الفاتورة 123 ABC", "اللَّهِ", "المبلغ",
            "نماذج", "المجموع ١٢٣٤",
            # A standalone ligature has no adjacent glyph to infer RTL from.
            "لا", "لأ", "لآ", "لإ", "السلام", "سلام", "بلا", "لا لا",
        ]
        # A later sheet exercises translated CSS coordinates alongside a run
        # for which converting the point origin to CSS would change its value.
        html = ('<!doctype html><html lang=ar dir=rtl><style>'
                'p{font:24px "Noto Sans Arabic"} p+p{break-before:page}</style>'
                + "".join(f"<p>{text}</p>" for text in lines) + "</html>")
        with foliwarp.Renderer(os.environ["FOLIWARP_FONT"], os.environ["FOLIWARP_ARABIC_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html)
        try:
            import pypdfium2 as pdfium
        except ImportError:
            pass
        else:
            with pdfium.PdfDocument(pdf) as doc:
                self.assertEqual(len(doc), len(lines))
                for index, line in enumerate(lines):
                    page = doc[index]
                    text = page.get_textpage()
                    try:
                        self.assertEqual(text.get_text_range().strip(), line)
                    finally:
                        text.close()
                        page.close()
        if sys.platform == "darwin" and shutil.which("swift"):
            reader = Path(__file__).with_name("check_pdfkit.swift")
            extracted = subprocess.check_output(["swift", str(reader)], input=pdf)
            self.assertEqual(json.loads(extracted), lines)
        xml = subprocess.check_output(["pdftotext", "-bbox-layout", "-", "-"], input=pdf)
        pages = ElementTree.fromstring(xml).findall(".//{*}page")
        self.assertEqual(len(pages), len(lines))
        for page, source in zip(pages, lines):
            words = page.findall(".//{*}word")
            self.assertEqual([w.text for w in words], [source])
            for w in words:
                for axis, dimension in (("x", "width"), ("y", "height")):
                    lo, hi = (float(w.get(axis + end)) for end in ("Min", "Max"))
                    self.assertTrue(0 <= lo < hi <= float(page.get(dimension)), w.attrib)

        if os.environ.get("FOLIWARP_REQUIRE_PLAIN_TEXT") == "1":
            # Check the consumer's default UTF-8 output separately. A correct
            # bbox result alone cannot detect a second visual-order pass.
            raw = subprocess.check_output(["pdftotext", "-", "-"], input=pdf)
            pages = raw.decode("utf-8").split("\f")
            if pages and not pages[-1].strip():
                pages.pop()
            self.assertEqual(len(pages), len(lines))
            controls = dict.fromkeys(range(0x202A, 0x202F))
            for index, (actual, source) in enumerate(zip(pages, lines), 1):
                with self.subTest(plain_page=index):
                    self.assertEqual(actual.strip().translate(controls), source)

    def test_font_file_replacement_only_affects_new_handles(self):
        from pathlib import Path
        from tempfile import TemporaryDirectory

        support = Path(__file__).resolve().parents[2] / "tests" / "support"
        original = (support / "binary-pairs.ttf").read_bytes()
        alternate = (support / "templates.ttf").read_bytes()
        self.assertEqual(len(original), len(alternate))
        html = "<!doctype html><style>body{font:16px PairTest}</style>1110 X21"
        library = os.environ["FOLIWARP_LIBRARY"]
        with TemporaryDirectory() as temp:
            path = Path(temp) / "same.ttf"
            path.write_bytes(original)
            with foliwarp.Renderer(path, library=library) as first:
                before = first.render(html)
                with foliwarp.Renderer(path, library=library) as second:
                    self.assertEqual(before, second.render(html))
                path.write_bytes(alternate)
                with foliwarp.Renderer(path, library=library) as third:
                    self.assertNotEqual(before, third.render(html))
                    path.unlink()
                    with self.assertRaises(foliwarp.RenderError):
                        foliwarp.Renderer(path, library=library)
                    self.assertEqual(before, first.render(html))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_inline_body_fragmentation_keeps_words_and_first_inset(self):
        tokens = [f"X{i:04d}" for i in range(600)]
        html = """<!doctype html><style>@page{size:320px 336px;margin:15px}
            body{font:12px/16px sans-serif;margin:6px;background:#eee;
            padding:12px;border:3px solid green}</style><body>"""
        for paged in (False, True):
            def pages(body):
                data = self.renderer.render(html + body, paged_js=paged)
                text = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=data)
                return [p.split() for p in text.decode().split("\f") if p.strip()]

            self.assertEqual(pages("Hello"), [["Hello"]])
            content = " ".join(tokens)
            actual = pages(content)
            self.assertGreater(len(actual), 1)
            self.assertEqual([word for page in actual for word in page], tokens)
            self.assertEqual(actual, pages("<div>" + content + "</div>"))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_negative_leading_uses_line_advance_at_page_breaks(self):
        # 306px printable, less a 2px top margin. At 16px padding the
        # first 24 lines fit exactly, even when glyphs exceed the line box.
        tokens = [f"X{i:04d}" for i in range(68)]
        for padding, counts in [(15, [24, 25, 19]), (16, [24, 25, 19]), (17, [23, 25, 20])]:
            css = f"""<!doctype html><style>@page{{size:320px 336px;margin:15px}}
                body{{margin:2px;font:16px/12px sans-serif;white-space:pre;
                padding-top:{padding}px}}</style><body>"""
            for wrapper in ("{}", "<div>{}</div>"):
                with self.subTest(padding=padding, wrapper=wrapper):
                    pdf = self.renderer.render(css + wrapper.format("\n".join(tokens)))
                    text = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=pdf)
                    pages = [p.split() for p in text.decode().split("\f") if p.strip()]
                    self.assertEqual([len(page) for page in pages], counts)
                    self.assertEqual([word for page in pages for word in page], tokens)

    @unittest.skipUnless(shutil.which("pdftoppm"), "requires Poppler")
    def test_page_canvas_and_sliced_body_borders(self):
        css = """<!doctype html><style>@page{size:320px 336px;margin:15px}
            body{margin:6px;font:12px/16px sans-serif;background:#eee;
                 padding:6px;border:3px solid green}"""
        white, grey, green = bytes([255]*3), bytes([238]*3), bytes([0,128,0])

        def pixel_at(pdf, page):
            ppm = subprocess.check_output(
                ["pdftoppm", "-singlefile", "-r", "96", "-f", str(page), "-"], input=pdf)
            header, size, maximum, pixels = ppm.split(b"\n", 3)
            self.assertEqual((header, size, maximum), (b"P6", b"320 336", b"255"))

            def pixel(x, y):
                pos = 3 * (320 * y + x)
                return pixels[pos:pos+3]
            return pixel

        short = pixel_at(self.renderer.render(css + "</style><body>Hello"), 1)
        self.assertEqual(short(10, 10), white)
        self.assertEqual(short(17, 17), grey)
        self.assertEqual(short(22, 33), green)
        self.assertEqual(short(22, 100), grey)
        self.assertEqual(short(100, 53), green)

        contained = pixel_at(self.renderer.render(css + "html{background:blue}</style><body>Hello"), 1)
        self.assertEqual(contained(17, 17), bytes([0, 0, 255]))
        self.assertEqual(contained(27, 27), grey)
        self.assertEqual(contained(100, 100), bytes([0, 0, 255]))

        text = "Word " * 600
        long_pdf = self.renderer.render(css + "</style><body>" + text)
        wrapped = self.renderer.render(css + "</style><body><div>" + text + "</div>")
        import re
        pages = int(re.search(rb"/Count\s+(\d+)", unpack_dictionaries(long_pdf))[1])
        # The final border follows the last line in either formatting context.
        direct_end = pixel_at(long_pdf, pages)
        nested_end = pixel_at(wrapped, pages)
        self.assertEqual([direct_end(22, y) for y in range(15, 321)],
                         [nested_end(22, y) for y in range(15, 321)])
        first, middle = (pixel_at(long_pdf, p) for p in (1, 2))
        self.assertEqual(first(100, 22), green)
        self.assertEqual(first(100, 319), grey)
        self.assertEqual(middle(100, 16), grey)
        self.assertEqual(middle(22, 16), green)
        self.assertEqual(middle(22, 319), green)

    def test_striped_table_preserves_document_space_edges(self):
        # A fractional line height gives each sheet a different snap phase.
        # Whitespace in the tbody start tag forces the full layout path.
        rows = "".join(f"<tr><td>{i}</td><td>Item {i%9}</td></tr>" for i in range(750))
        for parity in ("even", "odd"):
            html = """<!doctype html><style>@page{size:A4;margin:16mm}
                body{margin:0;font:13px/1.4 sans-serif}
                header{position:running(title)}
                .card{background:linear-gradient(black,white)}
                table{width:100%%;border-collapse:collapse}
                th,td{padding:3px;border-bottom:1px solid #abc}
                tr:nth-child(%s){background:#fafafa}</style>
                <h1>Summary</h1><table style='table-layout:fixed'>
                <thead><tr><th>ID</th><th>Item</th></tr></thead>
                <tbody>%s</tbody></table>""" % (parity, rows)
            with self.subTest(parity=parity):
                self.assertEqual(self.renderer.render(html),
                                 self.renderer.render(html.replace("<tbody>", "<tbody >")))

    def test_inline_body_images_survive_the_root_background_pass(self):
        # The same translucent red 38 x 16 image in two lossless encodings.
        images = [
            "webp;base64,UklGRhwAAABXRUJQVlA4TA8AAAAvJcADEAcQ/Y+aByKi/wEA",
            "png;base64,iVBORw0KGgoAAAANSUhEUgAAACYAAAAQCAYAAAB6Hg0eAAAANklEQVR4nM3OMQEAIAzAsK7+dWIDFHCvUZC5cAiSKImSKImSKImSKImSKImSKImSKIlyO/DzALzXAgUPw9x4AAAAAElFTkSuQmCC",
        ]
        for paged in (False, True):
            for src in images:
                page = "<!doctype html><style>body{background:#eee;padding:7px}</style><body>"
                img = '<img src="data:image/' + src + '">'
                direct = self.renderer.render(page + img, paged_js=paged)
                self.assertRegex(direct, rb"/Subtype\s*/Image\b")
                self.assertEqual(direct, self.renderer.render(
                    page + "<div>" + img + "</div>", paged_js=paged))

    def test_png_prediction_round_trips_rgb_and_soft_mask(self):
        import re
        import struct
        import zlib

        def chunk(tag, data):
            return (struct.pack(">I", len(data)) + tag + data +
                    struct.pack(">I", zlib.crc32(tag + data)))

        width, height = 83, 67
        # Vary RGB on the opaque half and alpha on the white half so
        # premultiplication cannot independently round a colour sample.
        pixels = bytearray()
        for y in range(height):
            for x in range(width):
                v = (5 * x + 3 * y) % 255
                pixels.extend((v, v, v, 255) if x < width // 2 else (255, 255, 255, v + 1))
        stride = width * 4
        rows = b"".join(b"\0" + pixels[i:i + stride] for i in range(0, len(pixels), stride))
        png = (b"\x89PNG\r\n\x1a\n" +
               chunk(b"IHDR", struct.pack(">IIBBBBB", width, height, 8, 6, 0, 0, 0)) +
               chunk(b"IDAT", zlib.compress(rows)) + chunk(b"IEND", b""))
        src = base64.b64encode(png).decode()
        pdf = self.renderer.render(f'<img src="data:image/png;base64,{src}">')
        planes = {}
        for head, data in re.findall(rb"\d+ 0 obj\n(<<[^\x00]*?)stream\n(.*?)\nendstream", pdf, re.S):
            if b"/Predictor 15" not in head or b"/Subtype /Image" not in head:
                continue
            n = int(re.search(rb"/Colors (\d+)", head)[1])
            self.assertIn(f"/Columns {width}".encode(), head)
            raw = zlib.decompress(data)
            row = n * width
            self.assertEqual(len(raw), (row + 1) * height)
            plane = bytearray()
            for off in range(0, len(raw), row + 1):
                mode = raw[off]
                self.assertIn(mode, (0, 1, 2))
                for x, v in enumerate(raw[off + 1:off + row + 1]):
                    base = 0
                    if mode == 1 and x >= n:
                        base = plane[-n]
                    if mode == 2:
                        base = plane[-row]
                    plane.append((base + v) % 256)
            planes[n] = bytes(plane)
        self.assertEqual(planes[1], pixels[3::4])
        self.assertEqual(planes[3], bytes(v for i, v in enumerate(pixels) if i % 4 != 3))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_unicode_ranges_preserve_distinct_codes_across_byte_boundaries(self):
        # Exercise more than one hundred CIDs and the 00FF to 0100 transition.
        text = "".join(chr(i) for i in range(0x100, 0x17f)) + "".join(
            chr(i) for i in range(0x410, 0x450))
        text += "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789"
        text += "ΑΒΓΔΕΖΗΘΙΚΛΜΝΞΟΠΡΣΤΥΦΧΨΩ"
        html = f'<style>@page{{size:3200px 150px;margin:0}}body{{font-size:12px}}</style>{text}'
        pdf = self.renderer.render(html)
        result = subprocess.run(["pdftotext", "-", "-"], input=pdf, capture_output=True, check=True)
        self.assertEqual("".join(result.stdout.decode("utf-8").split()), text)

    @unittest.skipUnless(shutil.which("pdfimages"), "requires Poppler pdfimages")
    def test_inline_image_occurrences_follow_fragmented_lines(self):
        # Reuse one resource. Count paint occurrences on each page, not XObjects.
        png = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
               "+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        img = f'<img width="280" height="190" src="data:image/png;base64,{png}">'
        style = """<!doctype html><style>@page{size:A4;margin:60px}
            body,p{margin:0;font:12px/15px sans-serif}
            img{vertical-align:top}span{display:inline-block;width:310px}</style>"""
        for case, body, expected in [
            ("one row", img * 2, [2]),
            ("body", img * 26, [10, 10, 6]),
            ("inline cards", ("<span>" + img + "</span>") * 18, [10, 8]),
            ("nested", "<div><p>" + " ".join([img] * 12) + "</p></div>", [8, 4]),
            ("breaks", "<p>" + "<br>".join([img] * 8) + "</p>", [5, 3]),
        ]:
            with self.subTest(case=case):
                pdf = self.renderer.render(style + "<body>" + body)
                listing = subprocess.run(["pdfimages", "-list", "-"], input=pdf,
                                         check=True, capture_output=True).stdout
                pages = [int(fields[0]) for line in listing.splitlines()
                         if len(fields := line.split()) > 2 and fields[2] == b"image"]
                self.assertEqual(pages, [i for i, n in enumerate(expected, 1) for _ in range(n)])

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_regular_table_above_16_bit_item_count(self):
        # Implicit tbody keeps the row streamer out of this test. 6,100
        # rows and 61,000 cells cross the item limit, not the row limit.
        rows = "".join(
            "<tr>" + "".join(f"<td>N{i}</td>" for i in range(start, start + 10)) + "</tr>"
            for start in range(0, 61000, 10)
        )
        html = ("<!doctype html><style>@page{size:800px 1040px;margin:20px}"
                "body{margin:0;font:10px/12px Arial}table{border-collapse:collapse;"
                "width:750px;table-layout:fixed}td{padding:0;border-bottom:1px solid #ddd}"
                "</style><table>" + rows + "</table>")
        import xml.etree.ElementTree as ET

        for direction, layout in [("ltr", "fixed"), ("ltr", "auto"), ("rtl", "fixed"), ("rtl", "auto")]:
            with self.subTest(direction=direction, layout=layout):
                source = html.replace("<table>", f'<table dir="{direction}">').replace(
                    "table-layout:fixed", f"table-layout:{layout}")
                pdf = self.renderer.render(source)
                # A second child in the final cell forces general grid placement.
                general = source.replace("</td></tr></table>", "<!--end--></td></tr></table>")
                self.assertTrue(pdf == self.renderer.render(general), "table placement changed the PDF")
                text = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=pdf)
                self.assertEqual(text.decode().split(), [f"N{i}" for i in range(61000)])
                # Logical order alone cannot detect an unmirrored RTL table.
                bbox = subprocess.check_output(
                    ["pdftotext", "-bbox", "-l", "1", "-", "-"], input=pdf)
                x = {w.text: float(w.attrib["xMin"]) for w in ET.fromstring(bbox).findall(".//{*}word")}
                self.assertEqual(x["N0"] > x["N9"], direction == "rtl")

    def test_rtl_regular_table_uses_physical_tracks(self):
        # Asymmetric widths and wrapping catch measuring in reverse order
        # but placing on the original track, or vice versa.
        rows = "".join(f"<tr><td>{i}</td><td>قيمة الطلب {i} ABC</td><td>42</td></tr>"
                       for i in range(18))
        html = ("<!doctype html><style>table{table-layout:fixed;width:283.5px;"
                "border-collapse:collapse}td{border:1px solid;padding:2px}</style>"
                "<table dir=rtl><colgroup><col style='width:12%'><col style='width:65%'>"
                "<col style='width:23%'></colgroup>" + rows + "</table>")
        general = html.replace("</td></tr></table>", "<!--end--></td></tr></table>")
        self.assertTrue(self.renderer.render(html) == self.renderer.render(general))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_large_implicit_grid_keeps_every_label_in_order(self):
        # Crossing line 32768 also crosses track-vector index 65535.
        html = ("<!doctype html><style>@page{size:400px 1040px;margin:20px}"
                "body{margin:0;font:8px/10px Arial}main{display:grid}</style><main>"
                + "".join(f"<div>N{i}</div>" for i in range(40000)) + "</main>")
        pdf = self.renderer.render(html)
        text = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=pdf)
        self.assertEqual(text.decode().split(), [f"N{i}" for i in range(40000)])

    @unittest.skipUnless(shutil.which("pdftotext") and shutil.which("pdfimages"),
                         "requires Poppler")
    def test_page_bounded_columns_and_tall_rows(self):
        # Chrome 159, 280px of usable height. Number each line to catch
        # duplicated or missing content even when the page count is right.
        import re

        style = """<!doctype html><style>@page{size:400px 320px;margin:20px}
            body,p{margin:0;font:12px/20px Arial}
            img{vertical-align:top}table{border-collapse:collapse;width:100%}
            td,th{vertical-align:top;padding:4px;border:1px solid}"""
        png = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
               "+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        img = f'<img width="14" height="14" src="data:image/png;base64,{png}">'

        def lines(n, photos=False):
            return "<br>".join(f"W{i:03d}" + (img if photos and i % 4 == 0 else "")
                                for i in range(n))

        def check(html, counts, images):
            pdf = self.renderer.render(style + html)
            raw = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=pdf)
            pages = raw.decode().split("\f")
            if not pages[-1].strip():
                pages.pop()
            self.assertEqual(len(pages), len(counts))
            start = 0
            for page, n in zip(pages, counts):
                self.assertEqual(re.findall(r"W\d{3}", page),
                                 [f"W{i:03d}" for i in range(start, start + n)])
                start += n
            listing = subprocess.check_output(["pdfimages", "-list", "-"], input=pdf)
            occurrences = [int(fields[0]) for line in listing.splitlines()
                           if len(fields := line.split()) > 2 and fields[2] == b"image"]
            self.assertEqual(occurrences, [i for i, n in enumerate(images, 1) for _ in range(n)])
            return pages, pdf

        columns = "{columns:2;column-gap:20px}</style><body>"
        for selector, body in [("body", f"<p>{lines(74)}</p>"),
                               ("section", f"<section>{lines(74)}</section>")]:
            with self.subTest(selector=selector):
                _, pdf = check(selector + columns + body, [28, 28, 18], [])
                # Only the last sheet is balanced (nine lines on each side).
                boxes = subprocess.check_output(
                    ["pdftotext", "-f", "3", "-l", "3", "-bbox", "-", "-"], input=pdf)
                left = [float(x) < 150 for x in re.findall(rb'<word xMin="([\d.]+)"', boxes)]
                self.assertEqual((sum(left), len(left) - sum(left)), (9, 9))

        pages, _ = check("section" + columns + "<div>Intro</div><section><p>" +
                         lines(74, True) + "</p></section><div>End</div>",
                         [26, 28, 20], [7, 7, 5])
        self.assertIn("Intro", pages[0])
        self.assertIn("End", pages[-1])

        header = "<thead><tr><th>Key</th><th>List</th></tr></thead>"
        lead = "<tr><td>First</td><td>Row</td></tr>"
        label, text = "<td>Tag</td>", "<td>" + lines(33, True) + "</td>"
        for prefix, cells, counts, images in [
            ("", label + text, [13, 14, 6], [4, 3, 2]),
            ("", text + label, [13, 14, 6], [4, 3, 2]),
            (lead, label + text, [12, 14, 7], [3, 4, 2]),
            (header, label + text, [12, 12, 9], [3, 3, 3]),
        ]:
            with self.subTest(prefix=prefix, label_first=cells.startswith(label)):
                pages, _ = check("</style><body><table>" + prefix + "<tr>" + cells +
                                 "</tr><tr><td>End</td><td>Done</td></tr></table>", counts, images)
                self.assertEqual([p.count("Tag") for p in pages], [1, 0, 0])
                self.assertEqual([p.count("Key") for p in pages], [int(prefix == header)] * 3)
                self.assertIn("End", pages[-1])

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_fragmented_word_coverage(self):
        import xml.etree.ElementTree as ET

        style = """<!doctype html><style>@page{size:400px 320px;margin:20px}
            body,p,ul{margin:0;font:12px/20px Arial}
            .columns{column-count:2;column-gap:20px}
            table{width:100%;border-collapse:collapse}
            td,th{padding:4px;border:1px solid;vertical-align:top}</style><body>"""

        def lines(start, n):
            return "<br>".join(f"W{i:03}" for i in range(start, start + n))

        # Page totals were measured independently with Chrome 159.0.8154.113.
        # Numbered lines catch a missing line replaced by a repeated one.
        def check(name, html, chrome_pages, unique, disclosures=None):
            pdf = self.renderer.render(style + html)
            xml = subprocess.check_output(["pdftotext", "-bbox", "-", "-"], input=pdf)
            pages = ET.fromstring(xml).findall(".//{*}page")
            tokens, counts, markers = [], [], []
            for index, page in enumerate(pages, 1):
                active = []
                words = sorted(page.iterfind(".//{*}word"), key=lambda w: float(w.get("yMin")))
                # Poppler can expose the disclosure triangle as a standalone
                # word with some fonts. Check it separately from body text.
                count = sum(w.text == "▾" for w in words) if disclosures is not None else 0
                markers.append(count)
                counts.append(len(words) - count)
                for word in words:
                    x, y, right, bottom = [float(word.get(k)) for k in ("xMin", "yMin", "xMax", "yMax")]
                    active = [a for a in active if a[3] > y]
                    for a in active:
                        self.assertFalse(min(right, a[2]) > max(x, a[0]) and min(a[3], bottom) > y,
                                         (name, index, word.text, a[4], x, y))
                    active.append((x, y, right, bottom, word.text))
                    if disclosures is None or word.text != "▾":
                        tokens.append(word.text)
            if disclosures is not None:
                self.assertIn(markers, ([0] * len(chrome_pages), disclosures), name)
                self.assertEqual([t for t in tokens if t.startswith("Key") and t != "Key"],
                                 ["Key0", "Key1", "Key2", "Key3"], name)
            self.assertEqual(len(tokens), sum(chrome_pages), name)
            self.assertEqual(counts, chrome_pages, name)
            self.assertCountEqual([t for t in tokens if t.startswith("W")],
                                  [f"W{i:03}" for i in range(unique)], name)
            return pages

        # A collapsed leading margin reduces only the first sheet. In
        # particular, columns already reserve it before placing their lines.
        for tag, margin in [("h1", 0), ("h1", 20), ("p", 20)]:
            prefix = f'<{tag} style="font:12px/20px Arial;margin:{margin}px 0 0">Title</{tag}>'
            case = f"{tag} {margin}px"
            check(case + " columns", prefix + f'<div class="columns"><p>{lines(0, 48)}</p></div>',
                  [25, 24] if margin else [27, 22], 48)
            check(case + " inline cell", prefix + f"<table><tr><td>{lines(0, 36)}</td></tr></table>",
                  [12, 14, 11] if margin else [13, 14, 10], 36)
            span = (f'<table><tr><td rowspan="3">First</td><td>{lines(0, 36)}</td></tr>'
                    '<tr><td>Next</td></tr><tr><td>End</td></tr></table>')
            check(case + " spanning cell", prefix + span, [13, 14, 12, 1] if margin else [14, 14, 12], 36)

        rows = "".join("<tr>" + ("<td rowspan=3>Set</td>" if i == 0 else "") +
                       f"<td>{lines(i*11, 11)}</td></tr>" for i in range(3))
        head = "<thead><tr><th>Key</th><th>Value</th></tr></thead>"
        foot = "<tfoot><tr><td>Last</td><td>Signed</td></tr></tfoot>"
        check("rowspan", f"<table>{rows}</table>", [14, 13, 7], 33)
        check("header", f"<table>{head}<tbody>{rows}</tbody></table>", [14, 13, 13], 33)

        # Each six-row span fits on a blank sheet, but not always below
        # the preceding rows. Only its last row can consume its full height.
        groups = "".join("<tr>" + ("<td rowspan=6>Set</td>" if i % 6 == 0 else "") +
                         f"<td>Row</td><td>W{i:03}</td></tr>" for i in range(24))
        heading = "<thead><tr><th>Key</th><th>Value</th><th>Extra</th></tr></thead>"
        check("short spans", f"<table>{heading}<tbody>{groups}</tbody></table>", [21, 20, 20], 24)

        # Both opening columns have only eight lines left. The nested
        # twelve-line wrapper needs a break despite fitting a blank page.
        partial = (f'<p>{lines(0, 6)}</p><div class="columns"><p>{lines(6, 8)}</p>'
                   f'<div><p>{lines(14, 6)}</p><p>{lines(20, 6)}</p></div><p>{lines(26, 35)}</p></div>')
        check("partial columns", partial, [22, 28, 11], 61)

        wrapped = ('<main><section class="columns"><div><p style="padding:4px;border:1px solid">' +
                   lines(0, 74) + '</p></div></section></main>')
        check("wrapper", wrapped, [27, 28, 19], 74)
        check("siblings", "<article><p>Intro</p>" + wrapped + "<p>After</p></article>", [26, 28, 22], 74)
        inside = ('<section class="columns"><p>' + lines(0, 20) +
                  '</p><div style="column-span:all">Across</div><p>' + lines(20, 44) + '</p></section>')
        check("spanner", inside, [27, 28, 10], 64)
        forced = ('<section class="columns"><p>Start</p><p style="break-before:column">' +
                  lines(0, 64) + '</p></section>')
        pages = check("forced", forced, [15, 28, 22], 64)
        self.assertGreater(next(float(w.get("xMin")) for w in pages[0].iterfind(".//{*}word")
                                if w.text == "W000"), 150)

        body = "".join(f"<tr><td>Row</td><td>W{i:03}</td></tr>" for i in range(24))
        pages = check("footer", f"<table>{head}{foot}<tbody>{body}</tbody></table>", [18, 18, 18, 10], 24)
        for page in pages:
            words = list(page.iterfind(".//{*}word"))
            self.assertEqual([w.text for w in words[-2:]], ["Last", "Signed"])
            self.assertGreater(float(words[-2].get("yMin")), float(words[-3].get("yMin")))
        body = "".join(f"<tr><td><details open><summary>Key{i}</summary><div>{lines(start, n)}</div>"
                       "</details></td><td>Value</td></tr>"
                       for i, (start, n) in enumerate([(0, 3), (3, 20), (23, 6), (29, 4)]))
        check("summary", f"<div style='overflow:auto'><table>{head}<tbody>{body}</tbody></table></div>",
              [15, 14, 14, 6], 33, disclosures=[2, 0, 2, 0])

    def test_gradient_image_planes(self):
        import re
        import zlib

        def images(body):
            pdf = self.renderer.render(
                "<!doctype html><style>@page{size:A5;margin:10mm}body{margin:0}</style>" + body
            )
            seen = 0
            for obj in pdf.split(b"endobj"):
                header, _, stream = obj.partition(b"stream\n")
                if b"/Subtype /Image" not in header:
                    continue
                seen += 1
                self.assertIn(b"/FlateDecode", header)

                def field(key):
                    return int(re.search(b"/" + key + rb" (\d+)", header)[1])

                stride = field(b"Width") * (3 if b"/DeviceRGB" in header else 1)
                data = zlib.decompress(stream[:field(b"Length")])
                self.assertEqual(len(data), stride * field(b"Height"))
                yield stride, data
            self.assertGreater(seen, 0)

        # Exercise both constant and varying RGB with an independent decoder.
        for width in (1, 5, 17, 85, 344, 481):
            for end in ("transparent", "rgba(0,0,255,.3)"):
                for stride, data in images(
                    f"<div style='width:{width}px;height:24px;"
                    f"background:linear-gradient(90deg,#398,{end})'></div>"
                ):
                    first = data[:stride]
                    self.assertTrue(any(first))
                    # The rest of the clipped image may be implicit zero
                    # rows. Every row inside the visible ramp must agree.
                    if len(data) > stride:
                        self.assertEqual(data[:18 * stride], first * 18)
                    blank = bytes(stride)
                    for offset in range(0, len(data), stride):
                        self.assertIn(data[offset:offset + stride], (first, blank))

        # The same ramp at different offsets must not reuse omitted rows.
        for top in (380, 82, 165, 380):
            for stride, data in images(
                f"<main style='padding-top:{top}px'>"
                "<div style='height:32px;background:linear-gradient(to right,"
                "rgba(80,90,100,.75),transparent)'></div></main>"
            ):
                row = round(top * 0.75) + 10
                self.assertTrue(any(data[row * stride:(row + 1) * stride]))

        # Packing may reorder image objects. Each clipped paint must
        # still contain the exact scanline of its isolated counterpart.
        bars = [
            f"<div style='height:24px;background:linear-gradient(90deg,"
            f"rgba({12 + i},100,42,.7),rgba(5,0,255,{(i % 4) / 10}))'></div>"
            for i in range(8)
        ]
        packed = list(images("".join(bars)))
        self.assertEqual(len(packed), 4)  # two color planes and two masks
        for index, bar in enumerate(bars):
            center = index * 18 + 9
            for stride, data in images(bar):
                expected = data[9 * stride:10 * stride]
                self.assertTrue(any(expected))
                self.assertTrue(any(
                    raw[center * step:(center + 1) * step] == expected
                    for step, raw in packed if step == stride
                ))

        # Chrome 159.0.8154.113, A5 with a 10mm margin. The 256px ramp
        # spans 192pt. Its origin is (28.5, 594.95996 - 28.5) in PDF
        # coordinates. Test all 193 samples against the original stops.
        for angle in (0, 90, 180, 270):
            horizontal = angle in (90, 270)
            planes = list(images(
                "<div style='width:256px;height:256px;background:"
                f"linear-gradient({angle}deg,#204060,rgba(0,0,255,.35))'></div>"
            ))
            [(stride, alpha)] = [p for p in planes if p[0] == 193]
            for x in range(193):
                k = max(0, x + (0 if horizontal else 594.95996 - 595)) / 192
                if angle in (0, 270):
                    k = 1 - k
                self.assertEqual(alpha[x if horizontal else x * stride],
                                 int(255.5 - 166 * k))

        # Guarded clips may share an image only outside each other's
        # footprint. Compare the complete decoded pixels with isolated
        # renders at the same positions, including a changing scanline.
        for direction in ("to bottom", "to right"):
            table = "<table style='border-collapse:collapse;table-layout:fixed;width:431.25px'>"
            rows = [
                f"<tr style='background:linear-gradient({direction},rgb({k},83,127),#456)'>"
                "<td style='height:36px;padding:0'></td><td style='padding:0'></td></tr>"
                for k in (11, 130, 80, 50)
            ]
            packed = list(images(table + "".join(rows) + "</table>"))
            self.assertEqual(len(packed), 2)
            for i, row in enumerate(rows):
                single = f"<div style='height:{i * 36}px'></div>" + table + row + "</table>"
                [(stride, data)] = images(single)
                start = (i * 27 + 2) * stride
                end = start + 23 * stride
                self.assertTrue(any(data[start:end]))
                self.assertTrue(any(step == stride and raw[start:end] == data[start:end]
                                    for step, raw in packed))

        # A flat row in the clipped patch must still occupy the entire row.
        for _, data in images(
            "<table style='border-collapse:collapse;width:73.25px;table-layout:fixed'>"
            "<tr style='background:linear-gradient(#123,#456);height:33px'>"
            "<td></td><td></td></tr></table>"
        ):
            self.assertTrue(any(data))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_empty_forced_break_resets_fractional_origin(self):
        import re

        def second_page(height):
            pdf = self.renderer.render(f"""<!doctype html><style>
                @page {{ size:A4; margin:18mm 15mm }}
                body {{ margin:0; font:9pt/1.48 Arial }}
                h1 {{ font-size:13.5pt; margin:14pt 0 9pt }}
                h2 {{ font-size:11pt; margin:12pt 0 0 }}
                p {{ margin:0 0 7pt }}
                </style><div style="height:{height}px">Start</div>
                <div style="break-before:page"></div><h1>Second</h1>
                <p>One<br>Two</p><h2>Next</h2>""")
            bbox = subprocess.check_output(
                ["pdftotext", "-f", "2", "-l", "2", "-bbox", "-", "-"], input=pdf)
            return re.findall(rb'<word [^>]*yMin="([^"]+)"[^>]*>([^<]+)', bbox)

        expected = second_page(90)
        self.assertEqual([w for _, w in expected], [b"Second", b"One", b"Two", b"Next"])
        for delta in (16, 31, 32, 33, 48):
            with self.subTest(delta=delta):
                self.assertEqual(second_page(90 + delta / 64), expected)

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_padded_inline_with_non_ascii_neighbor(self):
        import re

        def origins(padding):
            pdf = self.renderer.render(f"""<!doctype html><style>
                body {{ margin:0; font:9pt/1.48 Arial }}
                span {{ background:#cde; padding:1pt {padding}pt; border-radius:3pt }}
                </style><p>Text <span>Delta</span> more. İğne</p>""")
            bbox = subprocess.check_output(["pdftotext", "-bbox", "-", "-"], input=pdf)
            return {word: float(x) for x, word in
                    re.findall(rb'<word xMin="([^"]+)"[^>]*>([^<]+)', bbox)}

        plain, padded = origins(0), origins(4)
        for word, shift in ((b"Text", 0), (b"Delta", 4), (b"more.", 8)):
            self.assertAlmostEqual(padded[word] - plain[word], shift, delta=0.02)

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_single_registered_monospace_family(self):
        with foliwarp.Renderer(os.environ["FOLIWARP_FONT"],
                               os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            def render(family):
                return renderer.render(
                    f"<!doctype html><p style='font:16px {family}'>iWWx 0123</p>")

            self.assertEqual(render("monospace"),
                             render('"' + os.environ["FOLIWARP_MONO_FAMILY"] + '"'))

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_disjoint_cell_text_stops_before_an_overlapping_fill(self):
        import re
        import zlib

        def second_sheet(renderer, value):
            # Repeating the glyphs puts the subset in a known state before
            # the second page. Each rectangle has its own fill and border.
            row = f"<tr><td>{value}</td><td>11.90</td><td>11.90</td></tr>"
            family = os.environ["FOLIWARP_MONO_FAMILY"]
            pdf = renderer.render(f"""<!doctype html><html><head><style>
                @page {{size:A4; margin:12mm}}
                body {{margin:0; font:9.73px/17px "{family}", monospace}}
                table {{table-layout:fixed; width:378px; border-collapse:collapse}}
                td {{padding:4px 3px; border-bottom:1px solid #aaa; background:#ffe}}
                td+td {{background:#cde; color:#123}}
                </style></head><body><table><tbody>{row * 80}</tbody></table></body></html>""")
            pages = []
            for obj in pdf.split(b"endobj"):
                header, _, stream = obj.partition(b"stream\n")
                if b"FlateDecode" not in header or not stream:
                    continue
                content = zlib.decompress(stream)
                if b" Tm" in content and b" re" in content:
                    pages.append(content)
            self.assertGreaterEqual(len(pages), 2)
            return pages[1]

        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            ordinary = second_sheet(renderer, "11.90")
            overflow = second_sheet(renderer, "1" * 48)
        if b" 0 Td<" not in ordinary and b" Tc\n" not in ordinary:
            self.skipTest("this font uses a different positioning path")
        # One Tm per cell, with independent origins even inside a shared BT.
        blocks = lambda page: [s.count(b" Tm") for s in re.findall(rb"BT\n(.*?)ET", page, re.S)]
        self.assertIn(3, blocks(ordinary))
        self.assertEqual(sum(blocks(ordinary)), sum(blocks(overflow)))
        # The first run extends into cell two and must be painted before
        # that cell's background. The last two runs may still share BT.
        self.assertEqual(blocks(overflow)[:2], [1, 2])
        self.assertIn(b" re", overflow.split(b"ET", 1)[1].split(b"BT", 1)[0])

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_shared_character_spacing_preserves_individual_glyph_origins(self):
        import re
        import struct
        import zlib

        def f32(x):
            return struct.unpack("f", struct.pack("f", x))[0]

        family = os.environ["FOLIWARP_MONO_FAMILY"]
        row = "<tr><td>11.90</td><td>11</td><td>11.90</td></tr>"
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(f"""<!doctype html><html><head><style>
                @page {{size:A4; margin:12mm}}
                body {{margin:0; font:9.73px/17px "{family}", monospace}}
                table {{table-layout:fixed; width:378px; border-collapse:collapse}}
                td {{padding:4px 3px; border-bottom:1px solid #aaa; background:#ffe}}
                </style></head><body><table><tbody>{row * 80}</tbody></table></body></html>""")
        widths = re.search(rb"/W\s*\[0 \d+ (\d+)\]", unpack_dictionaries(pdf))
        if not widths or int(widths[1]) != 600:
            self.skipTest("requires a 600-unit fixed-pitch PDF subset")
        pages = []
        for obj in pdf.split(b"endobj"):
            header, _, data = obj.partition(b"stream\n")
            if b"FlateDecode" in header and data:
                content = zlib.decompress(data)
                if b" Tm" in content and b" re" in content:
                    pages.append(content)
        self.assertGreaterEqual(len(pages), 2)
        band = pages[1].split(b"BT\n", 1)[1].split(b"ET", 1)[0]
        header, first, short, last = band.split(b" Tm\n")
        size = f32(float(re.search(rb"([\d.]+) Tf", header)[1]))
        # First cell shares one correction but still shows one CID at a time.
        self.assertEqual(first.count(b"Tj"), 5)
        self.assertNotIn(b" Td", first)
        spacing = f32(float(re.search(rb"(-?[\d.]+) Tc", first)[1]))
        # The two-character cell resets Tc and supplies its own reference step.
        self.assertTrue(short.startswith(b"0 Tc\n"))
        step = f32(float(re.search(rb"([\d.]+) 0 Td", short)[1]))
        self.assertEqual(f32(f32(f32(600 * size) / 1000) + spacing), step)
        # Rounding at this wider x makes implicit positioning unsafe.
        self.assertEqual(last.count(b" Td"), 4)

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_short_cell_spacing_rechecks_the_absolute_origin(self):
        import re
        import zlib

        family = os.environ["FOLIWARP_MONO_FAMILY"]
        row = "<tr><td>11111</td><td>111</td><td>111</td></tr>"
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(f"""<!doctype html><style>
                @page {{size:A4; margin:12mm}}
                body {{margin:0; font:9.73px/17px "{family}", monospace}}
                table {{table-layout:fixed; width:378px; border-collapse:collapse}}
                td {{padding:4px 3px; border-bottom:1px solid #aaa; background:#ffe}}
                td+td {{background:#cde; color:#123}}
                </style><table><tbody>{row * 80}</tbody></table>""")
        widths = re.search(rb"/W\s*\[0 \d+ (\d+)\]", unpack_dictionaries(pdf))
        if not widths or int(widths[1]) != 600:
            self.skipTest("requires a 600-unit fixed-pitch PDF subset")
        pages = []
        for obj in pdf.split(b"endobj"):
            header, _, data = obj.partition(b"stream\n")
            if b"FlateDecode" in header and data:
                content = zlib.decompress(data)
                if b" Tm" in content and b" re" in content:
                    pages.append(content)
        self.assertGreaterEqual(len(pages), 2)
        for page in pages[1:]:
            # The first row of each page must establish its own style.
            band = page.split(b"BT\n", 1)[1].split(b"ET", 1)[0]
            header, first, middle, last = band.split(b" Tm\n")
            self.assertIn(b" Tf", header)
            self.assertIn(b" Tc", first)
            self.assertEqual(middle.count(b"Tj"), 3)
            self.assertNotIn(b" Tc", middle)
            self.assertNotIn(b" Td", middle)
            self.assertTrue(last.startswith(b"0 Tc\n"))
            self.assertEqual(last.count(b" Td"), 2)
            self.assertEqual(last.count(b"Tj"), 3)

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_streamed_rows_restart_the_snap_phase_under_repeated_headers(self):
        import zlib

        family = os.environ["FOLIWARP_MONO_FAMILY"]
        rows = "".join(f"<tr><td>{i:04}</td><td>77</td></tr>" for i in range(620))
        html = f"""<!doctype html><html><head><style>
            @page {{size:A4; margin:32px 40px 745px}}
            body {{margin:0; font:10px/16px "{family}", monospace}}
            table {{width:400px; border-collapse:collapse; table-layout:fixed}}
            th,td {{padding:2.25px 4px; border-bottom:1px solid #123456}}
            th {{background:#ffcc00; font-weight:400}}
            tbody tr:nth-child(even) td {{background:#fb4}}
            .intro {{margin-bottom:2.25px; background:#eee;
                     border-radius:6px; border-left:2px solid #225}}
            </style></head><body><div class="intro">Summary</div>
            <table><thead><tr><th>No</th><th>Qty</th></tr></thead>
            <tbody>{rows}</tbody></table></body></html>"""
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html)

        pages = []
        for obj in pdf.split(b"endobj"):
            header, _, stream = obj.partition(b"stream\n")
            if b"FlateDecode" in header and stream:
                ops = zlib.decompress(stream)
                if b" Tm" in ops and b" re" in ops:
                    pages.append(ops)

        # Chrome 159.0.8154.113. Each page consumes 346 CSS pixels. The
        # 21.5px row height and 2.25px intro margin must not share a phase.
        self.assertEqual(len(pages), 42)
        self.assertGreaterEqual(pages[0].count(b"\nW\n"), 2)
        for page, offset, y, height in ((1, 346, 389, 21), (2, 692, 713, 22)):
            with self.subTest(page=page + 1):
                self.assertIn(f"125 {(32 - offset) * 3.125:g} cm".encode(), pages[page])
                self.assertIn(f"0 {offset} 200 21 re".encode(), pages[page])
                self.assertIn(f"0 {y} 200 {height} re".encode(), pages[page])
                self.assertIn(f"200 {y} 200 {height} re".encode(), pages[page])

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_row_forms_keep_cell_origins_and_image_resources(self):
        import re
        import zlib

        family = os.environ["FOLIWARP_MONO_FAMILY"]
        css = f"""@page {{size:A4; margin:5px 5px 1010px}}
            body {{margin:0; font:9.73px/17px "{family}", monospace}}
            table {{width:386px; border-collapse:collapse; table-layout:fixed}}
            td {{background:#abc; color:#152; padding:2px 3px;
                border-bottom:1px solid #617}}
            td:nth-child(even) {{background:#def}}"""

        def table(count):
            rows = "".join("<tr>" + "".join(f"<td>{i:03}{j:02}</td>" for j in range(6))
                           + "</tr>" for i in range(count))
            return f"<!doctype html><style>{css}</style><table><tbody>{rows}</tbody></table>"

        html = table(145)
        png = ("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk"
               "+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        image = f'<img style="position:fixed;width:8px;height:8px" src="data:image/png;base64,{png}">'
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html)
            mixed = renderer.render(html.replace("<table>", image + "<table>"))
            # The first page of a shorter table uses ordinary absolute anchors.
            short = renderer.render(table(12))
            self.assertEqual(pdf, renderer.render(html.replace("<tbody>", "<tbody >")))
            self.assertEqual(pdf, renderer.render(html))
        self.assertRegex(unpack_dictionaries(pdf), rb"/XObject \d+ 0 R")
        self.assertRegex(unpack_dictionaries(mixed), rb"/XObject <<[^>]+/x0 \d+ 0 R[^>]+/R[A-P]{2} \d+ 0 R")

        def codes(line):
            import codecs
            # Each glyph must remain a separate show operation. Whitespace
            # between the operator and a string delimiter is optional.
            for hx, raw in re.findall(rb"(?:<([A-F0-9]+)>|\(([^()]*)\)) ?Tj", line):
                # The ordinary writer also uses octal and control escapes.
                data = bytes.fromhex(hx.decode()) if hx else codecs.escape_decode(raw)[0]
                self.assertEqual(len(data), 2)
                yield data

        def line_origins(ops):
            from decimal import Decimal
            # Tj advances the text pen without changing the line matrix.
            for line in ops.split(b"\n"):
                if line == b"BT":
                    rise = Decimal(0)
                elif line.endswith(b" Ts"):
                    rise = Decimal(line.decode().split()[-2])
                elif line.endswith(b" Tm"):
                    x, y = map(Decimal, line.decode().split()[-3:-1])
                elif line.endswith(b" Td"):
                    dx, dy = map(Decimal, line.decode().split()[-3:-1])
                    x, y = x + dx, y - dy
                elif line.endswith(b"Tj"):
                    for cid in codes(line):
                        yield x, y - rise, cid

        for data in (short, pdf, mixed):
            pages, forms = [], []
            for obj in data.split(b"endobj"):
                head, _, body = obj.partition(b"stream\n")
                if not body or b"/FlateDecode" not in head:
                    continue
                ops = zlib.decompress(body)
                # A string delimiter also terminates the previous operator.
                ops = re.sub(rb"(?<= T[mdc])(?=[(<])", b"\n", ops)
                if b"/Subtype /Form" in head:
                    forms.append(ops)
                elif b" Tm" in ops:
                    pages.append(ops)
            if data is short:
                reference = list(line_origins(pages[0]))
                self.assertTrue(reference)
                continue
            self.assertEqual(list(line_origins(pages[0])), reference)
            self.assertGreater(len(forms), 0)
            self.assertLess(len(forms), len(pages))
            self.assertTrue(all(b" re\nf" in ops and b" cm" not in ops for ops in forms))
            reused = [ops for ops in pages if re.search(rb"/R[A-P]{2} Do", ops)]
            self.assertGreater(len(reused), len(pages) // 2)
            self.assertRegex(reused[0], rb"3\.125 0 0 3\.125 0 [\d.]+ cm\n/R")
            self.assertIn(b" Ts\n", reused[0])
            # A relative move after five CIDs starts a new cell.
            cells = re.findall(rb"((?:[^\n]*Tj\n)+)\d+(?:\.\d+)? 0 Td\n", reused[0])
            self.assertTrue(any(len(list(codes(cell))) == 5 for cell in cells))

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_tracked_column_preserves_individual_shows_and_resets_spacing(self):
        import re
        import zlib

        family = os.environ["FOLIWARP_MONO_FAMILY"]
        html = f"""<!doctype html><style>
            @page {{ size:A4; margin:5px 5px 1020px }}
            body {{ margin:0; font:9.2px/17px "{family}", monospace }}
            table {{ table-layout:fixed; width:378px; border-collapse:collapse }}
            td {{ background:#ffe; padding:2px 3px; border-bottom:1px solid #aaa }}
            td:first-child {{ letter-spacing:.04em }}
            td+td {{ background:#cde; color:#123 }}
            </style><table><tbody>"""
        html += "<tr><td>12345</td><td>11790</td><td>45321</td></tr>" * 120
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html + "</tbody></table>")

        found = 0
        for obj in pdf.split(b"endobj"):
            head, _, body = obj.partition(b"stream\n")
            if not body or b"/FlateDecode" not in head:
                continue
            ops = zlib.decompress(body)
            # A string delimiter also terminates the previous operator.
            ops = re.sub(rb"(?<= T[mdc])(?=[(<])", b"\n", ops)
            for band in re.findall(rb"BT\n(.*?)ET\n", ops, re.S):
                settings = list(re.finditer(rb"(-?[0-9.]+) Tc\n", band))
                if len(settings) < 2 or float(settings[0][1]) < .3:
                    continue
                # The next column has no tracking. The two columns use
                # separate glyph shows even when the advances are implicit.
                first = band[settings[0].end():settings[1].start()]
                self.assertEqual(first.count(b"Tj"), 5)
                self.assertLess(abs(float(settings[1][1])), .001)
                self.assertGreaterEqual(band[settings[1].end():].count(b"Tj"), 5)
                found += 1
        self.assertGreater(found, 0)

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR"), "requires IBM Plex Sans")
    def test_cached_pairs_match_fresh_table_advances(self):
        from pathlib import Path

        # Fractional size with kerning. Exercise repeated phrases and digit
        # substitution below the 16-page threshold for shared row forms.
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexSans-Regular.ttf"
        labels = ("Winter coats", "Travel journal", "Yesterday morning", "Winter",
                  "Vegetable garden", "Rate review", "Twelve trees", "Warm tea")
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            for count in (310, 395):
                html = """<!doctype html><html><head><style>@page{size:A4;margin:14mm}
                    body{margin:0;font:8pt "IBM Plex Sans"}
                    table{width:100%;table-layout:fixed;border-collapse:collapse}
                    th,td{font-weight:400;padding:4pt;border-bottom:1px solid gray}
                    </style></head><body><table><thead><tr><th>Route</th><th>Id</th><th>Item</th></tr></thead><tbody>"""
                html += "".join(f"<tr><td>{labels[i % 8]}</td><td>V-{i:05d}</td>"
                                f"<td>{labels[i % 5]}</td></tr>" for i in range(count))
                html += "</tbody></table></body></html>"
                normal = renderer.render(html.replace("<tbody>", "<tbody >"))
                for repeat in range(3):
                    self.assertEqual(renderer.render(html), normal, (count, repeat))

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR") and shutil.which("pdftotext"),
                         "requires IBM Plex Mono, IBM Plex Sans and Poppler")
    def test_reusable_cells_preserve_text_and_skip_short_pages(self):
        import re
        import zlib
        from pathlib import Path

        # Alternate two faces and mix repeated labels with unique digits.
        # Only the larger page's commands exceed the DEFLATE window.
        labels = ("Aubergine harvest", "Field inspection", "Cherry picking",
                  "Grape collection", "Melon deliveries", "Packing oranges",
                  "Pepper sorting", "Banana loading")
        orders = [(f"Order{i:06}", labels[i % len(labels)], f"Batch {i:04}")
                  for i in range(1560)]
        rows = "".join(
            f'<tr><td>{order}</td><td class="word">{label}</td><td>{batch}</td>'
            '<td>21.35 units now</td><td>Line item code</td><td>Good quality</td></tr>'
            for order, label, batch in orders
        )
        html = f"""<!doctype html><html><head><style>
            @page {{size:A4; margin:56px 42px}}
            body {{margin:0; font:11.2px/23px 'IBM Plex Mono'}}
            table {{width:690px; table-layout:fixed; border-collapse:collapse}}
            td,th {{padding:2px 2.125px; border-bottom:1px solid #abc}}
            th {{font-weight:400}} td.word {{font-family:'IBM Plex Sans'}}
            tbody tr:nth-child(even) td {{background:#abc}}
            </style></head><body><div>Records</div><table><thead><tr>
            {'<th>Label</th>' * 6}</tr></thead><tbody>{rows}</tbody></table></body></html>"""

        fonts = Path(os.environ["FOLIWARP_PLEX_DIR"])
        with foliwarp.Renderer(str(fonts / "IBMPlexMono-Regular.ttf"),
                               str(fonts / "IBMPlexSans-Regular.ttf"),
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            for margin, reuse in (("56px 42px", True), ("32px 42px 745px", False)):
                pdf = renderer.render(html.replace("56px 42px", margin))
                forms = []
                for obj in pdf.split(b"endobj"):
                    head, _, stream = obj.partition(b"stream\n")
                    if b"/Subtype /Form" in head and b"/FlateDecode" in head:
                        if b"BT\n" in zlib.decompress(stream):
                            forms.append(head)
                self.assertEqual(bool(forms), reuse)
                self.assertLessEqual(len(forms), len(labels))
                text = subprocess.run(["pdftotext", "-raw", "-", "-"], input=pdf,
                                      check=True, capture_output=True).stdout.decode()
                self.assertEqual(re.findall(r"(Order\d{6}) (.+?) (Batch \d{4})", text), orders)

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR") and shutil.which("pdftotext"),
                         "requires IBM Plex Mono and Poppler")
    def test_repeated_text_form_preserves_each_header_and_body(self):
        import re
        import zlib
        from pathlib import Path

        # Use an odd page stride. Later pages cross a decimal
        # precision boundary in the large stitched translation.
        labels = "".join(f"<th>Heading{i:02}</th>" for i in range(7))
        rows = "".join("<tr>" + "".join(f"<td>A{i:04}{j:02}</td>" for j in range(7))
                       + "</tr>" for i in range(2030))
        html = """<!doctype html><html><head><style>
            @page {size:A4; margin:56px 40px}
            body {margin:0; font:9.73px/19px 'IBM Plex Mono'}
            table {width:690px; table-layout:fixed; border-collapse:collapse}
            td,th {padding:2px 1.5px; border-bottom:1px solid #abc}
            th {background:#eee; font-weight:400; color:#245}
            tbody tr:nth-child(even) td {background:#abc}
            </style></head><body><div>Records</div><table><thead><tr>""" + labels + (
            "</tr></thead><tbody>" + rows + "</tbody></table></body></html>")
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexMono-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html)
        headings = []
        large_offsets = 0
        for obj in pdf.split(b"endobj"):
            head, _, data = obj.partition(b"stream\n")
            if b"/FlateDecode" not in head or not data:
                continue
            ops = zlib.decompress(data)
            if b"/Subtype /Form" in head and b"BT\n" in ops:
                headings.append(head)
            # A binary32 round trip can have two different decimal
            # spellings. Quartz needs the same one on both sides of Do.
            for outer, body in re.findall(
                rb"1 0 0 1 0 (-[0-9.]+) cm\n4[.]16666684[^/]+/\w+ Do\nQ\nq\n"
                rb"3[.]125 0 0 3[.]125 [0-9.]+ (-[0-9.]+) cm", ops
            ):
                self.assertEqual(outer, body)
                if float(outer) < -131072 and b"." in outer:
                    large_offsets += 1
        self.assertGreater(large_offsets, 0)
        self.assertEqual(len(headings), 1)
        self.assertIn(b"/Font", headings[0])
        text = subprocess.run(["pdftotext", "-raw", "-", "-"], check=True,
                              input=pdf, capture_output=True).stdout
        pages = text.rstrip(b"\x0c").split(b"\x0c")
        self.assertGreater(len(pages), 44)
        for page in pages:
            self.assertEqual(re.findall(rb"Heading\d\d", page),
                             [f"Heading{j:02}".encode() for j in range(7)])
        self.assertEqual(re.findall(rb"A\d{6}", text),
                         [f"A{i:04}{j:02}".encode() for i in range(2030) for j in range(7)])

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR"),
                         "requires regular IBM Plex Mono and Sans test fonts")
    def test_adjusted_cell_resumes_from_the_line_origin(self):
        import re
        import zlib
        from pathlib import Path

        def streams(pdf):
            for obj in pdf.split(b"endobj"):
                head, _, body = obj.partition(b"stream\n")
                if not body or b"/FlateDecode" not in head:
                    continue
                yield zlib.decompress(body)

        def bands(pdf):
            for content in streams(pdf):
                yield from re.findall(rb"BT\n(.*?)ET\n", content, re.S)

        def table(count, word, line=17, padding=2):
            rows = "".join(f"<tr><td>{i:05}</td><td>{word}</td><td>45060</td>"
                           "<td>53124</td><td>37789</td><td>54321</td></tr>"
                           for i in range(count))
            style = f"""<!doctype html><style>
                @page {{ size:A4; margin:5px 5px 1010px }}
                body {{ margin:0; font:9.73px/{line}px "IBM Plex Mono" }}
                table {{ table-layout:fixed; border-collapse:collapse; width:600px }}
                td {{ background:#abc; color:#152; border-bottom:1px solid #617;
                     padding:{padding}px 3px }}
                td:nth-child(2) {{ font-family:"IBM Plex Sans"; background:#def }}
                </style>"""
            return style + "<table><tbody>" + rows + "</tbody></table>"

        fonts = Path(os.environ["FOLIWARP_PLEX_DIR"])
        with foliwarp.Renderer(str(fonts / "IBMPlexMono-Regular.ttf"),
                               str(fonts / "IBMPlexSans-Regular.ttf"),
                               library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            short = renderer.render(table(3, "Approval"))
            long = renderer.render(table(135, "Approval"))
            precise = renderer.render(table(135, "November"))
            tight = renderer.render(table(255, "November", line=7, padding=0))

        # Repeated tables use one default width for a genuinely uniform
        # subset. The proportional face still needs real CID widths, even
        # though some of its glyphs share the same advance.
        self.assertRegex(unpack_dictionaries(precise), rb"/DW 600\s+/CIDToGIDMap /Identity\s*>>")
        self.assertRegex(unpack_dictionaries(precise), rb"/DW 0\s+/CIDToGIDMap /Identity\s+/W \[0 \[")
        self.assertNotIn(b"/DW 600", short)

        # On a short page each inter-glyph move in Approval is explicit.
        move = rb"([0-9.]+) 0 Td"
        steps = next(re.findall(move, b) for b in bands(short) if b.count(b"Tj") == 8)
        self.assertEqual(len(steps), 7)
        # The long document adjusts the first four advances in the shows.
        # The fifth needs an explicit move from the last line origin.
        mixed = rb"((?:\[\(..\)[-.0-9]+\]TJ\n?){4})\(..\)Tj\n" + move
        observed = [float(m[2]) for b in bands(long)
                    for m in re.finditer(mixed, b, re.S)]
        self.assertGreater(len(observed), 100)
        for distance in observed:
            self.assertAlmostEqual(distance, sum(map(float, steps[:5])), delta=1 / 65536)

        # The shorter decimal search can encode every advance in November.
        # Check both the single-CID shows and the last unadjusted glyph.
        adjusted = rb"(?:\[\(..\)[-.0-9]+\]TJ\n?){7}\(..\) Tj"
        self.assertGreater(sum(len(re.findall(adjusted, b, re.S))
                               for b in bands(precise)), 100)

        # A regular row leaves room to share a text object across baselines.
        # Tight line boxes let the next row's fill overlap the previous ink.
        self.assertGreater(max(b.count(b" Ts") for b in bands(precise)), 1)
        self.assertEqual(max(b.count(b" Ts") for b in bands(tight)), 1)
        # Two paint calls can reuse the first form's scale via a relative
        # translation. An intervening restore would end the shared scope.
        replay = rb" Do\n1 0 0 1 0 [0-9]+ cm\n/[^ ]+ Do"
        self.assertTrue(any(re.search(replay, ops) for ops in streams(precise)))

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR"),
                         "requires the regular IBM Plex Mono test font")
    def test_sequence_encoder_preserves_codes_and_sparse_boundaries(self):
        import codecs
        import re
        import zlib
        from pathlib import Path

        def table(columns):
            # Same text, origin and number of lines. Only the horizontal
            # coverage differs. Sparse pages must retain separate shows.
            row = "<tr>" + "<td>AB0123456</td>" * columns + "</tr>"
            return """<!doctype html><style>
                @page {size:A4; margin:12mm}
                body {margin:0; font:9.73px/18px 'IBM Plex Mono'}
                table {width:700px; table-layout:fixed; border-collapse:collapse}
                td {padding:3px; border-bottom:1px solid #8ac; background:white}
                td:nth-child(even) {background:#efd}
                </style><table><tbody>""" + row * 930 + "</tbody></table>"

        def text_pages(data):
            for obj in data.split(b"endobj"):
                head, _, body = obj.partition(b"stream\n")
                if not body or b"/FlateDecode" not in head:
                    continue
                ops = zlib.decompress(body)
                if b" Tm" in ops:
                    yield ops

        def shows(data):
            for ops in text_pages(data):
                # This subset uses only CIDs 1 through 9. Decode both
                # ordinary hex/octal operands and the one-byte alias.
                for hx, literal in re.findall(rb"(?:<([0-9A-Fa-f]+)>|\(([^()]*)\)) ?Tj", ops):
                    if literal and 0x81 <= literal[0] <= 0x89:
                        yield b"".join((b - 0x80).to_bytes(2, "big") for b in literal)
                    else:
                        yield bytes.fromhex(hx.decode()) if hx else codecs.escape_decode(literal)[0]
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexMono-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            dense = renderer.render(table(10))
            rows = table(10).replace("9.73px", "10.125px")
            longer = renderer.render(rows)
            # Widen the same column after its plan was compiled. Each CID
            # must survive replay even when a safe show spans >5 glyphs.
            def widen(columns, size, count):
                cell = "AB0123456"
                row = "<tr>" + f"<td>{cell}</td>" * columns + "</tr>"
                wide = row.replace(cell, (cell * 8)[:count])
                html = table(columns).replace("9.73px", f"{size}px")
                return renderer.render(html.replace(row * 930, row * 465 + wide * 465))

            extended = widen(4, 12.5, 18)
            full = widen(2, 7.75, 64)
            # Grow the subset past the one-byte range on a late page.
            # Earlier pages must keep their codes, even once the same
            # nine ASCII glyphs need two-byte codes again.
            extra = "".join(chr(i) for i in range(192, 384))
            wide = "".join(
                "<tr>" + "".join(f"<td>{extra[j:j+2]}</td>"
                                 for j in range(i, i + 20, 2)) + "</tr>"
                for i in range(0, len(extra), 20)
            )
            end = ("<tr>" + "<td>AB0123456</td>" * 10 + "</tr>") * 100
            late = renderer.render(rows.replace("</tbody>", wide + end + "</tbody>"))
            sparse = renderer.render(table(2))
            self.assertEqual(dense, renderer.render(table(10)))
        cells = list(shows(dense))
        self.assertTrue(any(len(code) == 4 for code in cells))
        self.assertTrue(any(len(code) == 10 for code in shows(longer)))
        self.assertTrue(all(len(code) in (2, 4, 6, 8, 10) for code in cells))
        self.assertIn(b"/CMapName /FW2", dense)
        # The one-byte code space must not admit a bare escape character.
        mappings = [zlib.decompress(data) for header, data in
                    (obj.partition(b"stream\n")[::2] for obj in dense.split(b"endobj"))
                    if b"/CMapName /FW2" in header and b"/FlateDecode" in header]
        self.assertEqual(len(mappings), 1)
        self.assertIn(b"<80> <FF> 0", mappings[0])
        resources = re.findall(rb"/Resources (\d+) 0 R", unpack_dictionaries(dense))
        self.assertTrue(resources and len(set(resources)) < len(resources))
        codes = b"".join(cells)
        word = b"".join(i.to_bytes(2, "big") for i in range(1, 10))
        self.assertEqual(codes, word * (930 * 10))
        # Keep the independent extraction anchor even for isolated pairs.
        # Every cell must still decode to exactly the same nine CIDs.
        row = bytearray()
        anchors = 0
        for code in cells:
            row.extend(code)
            if code.endswith(word[-2:]):
                self.assertEqual(code, word[-2:])
                self.assertEqual(row, word)
                anchors += 1
                row.clear()
        self.assertEqual(anchors, 930 * 10)
        self.assertFalse(row)
        self.assertGreater(max(map(len, shows(extended))), 10)
        self.assertEqual(b"".join(shows(extended)), word * (465 * 4 * 3))
        self.assertEqual(b"".join(shows(full)),
                         word * (465 * 2) + (word * 8)[:128] * (465 * 2))
        self.assertEqual(b"".join(shows(longer)), codes)
        pages = list(text_pages(late))
        self.assertTrue(any(b"(\x81" in page for page in pages[:-1]))
        self.assertNotIn(b"(\x81", pages[-1])
        self.assertIn(b"(\x00\x01)", pages[-1])
        # The first four strips establish density. Once proven, their
        # eligible boundaries can be joined just like later strips.
        # Skip the initial page while the font subset still uses two-byte codes.
        pages = (ops.split(b" Ts\n")[1:6] for ops in text_pages(dense))
        strips = next(group for group in pages
                      if len(group) == 5 and b"(\x81)Tj" in group[0])
        for strip in strips:
            self.assertRegex(strip, rb"\([\x81-\x89]{2,}\)Tj")
        sparse_cells = list(shows(sparse))
        self.assertEqual(set(map(len, sparse_cells)), {2})
        self.assertEqual(b"".join(sparse_cells), word * (930 * 2))

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR") and shutil.which("pdftotext"),
                         "requires IBM Plex Sans and Poppler")
    def test_streamed_proportional_cells_keep_compact_adjusted_text(self):
        import zlib
        from pathlib import Path

        html = """<!doctype html><html><head><style>
            @page {size:A4; margin:32px 40px 745px}
            body {margin:0; font:7.3pt/19px 'IBM Plex Sans'}
            table {width:550px; table-layout:fixed; border-collapse:collapse}
            td,th {padding:2.25px 3px; border-bottom:1px solid #abc}
            th {background:#aaa; font-weight:400}
            tbody tr:nth-child(even) td {background:#dde}
            </style></head><body><div>Records</div><table><thead>
            <tr><th>Month</th><th>Action</th><th>Form</th></tr></thead><tbody>"""
        row = "<tr><td>November</td><td>Approval</td><td>Wave Order</td></tr>"
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexSans-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            pdf = renderer.render(html + row * 820 + "</tbody></table></body></html>")

        # Both the reusable phrase and the adjustment array must use the
        # active font's code width, including after the header is replayed.
        streams = []
        for obj in pdf.split(b"endobj"):
            header, _, data = obj.partition(b"stream\n")
            if b"/FlateDecode" in header and data:
                streams.append(zlib.decompress(data))
        self.assertRegex(b"\n".join(streams), rb"\[\([\x2a-\x5b\x5d-\xcd]\)[-.0-9]+\]TJ")
        text = subprocess.check_output(["pdftotext", "-raw", "-", "-"], input=pdf)
        body = b"".join(text.split()).replace(b"MonthActionForm", b"").replace(b"Records", b"")
        self.assertEqual(body, b"NovemberApprovalWaveOrder" * 820)

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR") and shutil.which("pdftotext"),
                         "requires IBM Plex Sans and Poppler")
    def test_replayed_pairs_keep_the_first_advance_and_margin_text(self):
        import zlib
        from pathlib import Path

        # At this print size, merging the nominal W and the Wa adjustment
        # before quantization adds one 16.16 unit. Exercise both a new CID
        # and its later appearances, with the margin outside the body clip.
        html = """<!doctype html><style>
            @page {size:A4; margin:12mm; @top-left {content:'Dispatch'}}
            body {margin:0; font:7.3pt/19px 'IBM Plex Sans'}
            table {width:100%; table-layout:fixed; border-collapse:collapse}
            td {padding:3px; border-bottom:1px solid #abc; background:#dde}
        </style><table><tbody>"""
        row = "<tr><td>Wave Order</td><td>Wave Item</td><td>Way Bill</td></tr>"
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexSans-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as r:
            pdf = r.render(html + row * 840 + "</tbody></table>")

        def commands():
            # A shared clip may be stored verbatim or Flate encoded.
            for obj in pdf.split(b"endobj"):
                head, _, body = obj.partition(b"stream\n")
                if body:
                    yield (zlib.decompress(body) if b"/FlateDecode" in head
                           else body.split(b"endstream", 1)[0])

        data = b"\n".join(commands())
        self.assertIn(b"8.572113 0 Td", data)
        self.assertNotIn(b"8.5721283 0 Td", data)
        self.assertIn(b"re\nW*\nn", data)
        text = subprocess.run(["pdftotext", "-raw", "-", "-"], check=True,
                              input=pdf, capture_output=True).stdout
        sheets = [s for s in text.split(b"\f") if s.strip()]
        self.assertGreaterEqual(len(sheets), 16)
        self.assertTrue(all(s.count(b"Dispatch") == 1 for s in sheets))
        body = b"".join(text.replace(b"Dispatch", b"").split())
        self.assertEqual(body, b"WaveOrderWaveItemWayBill" * 840)

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR") and shutil.which("pdftotext"),
                         "requires the IBM Plex Mono test font and Poppler")
    def test_one_byte_codes_preserve_text_across_pages(self):
        import re
        import zlib
        from pathlib import Path

        # Exercise digits and both cases across the switch to compact codes.
        letters = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789" + "ABCDEFGHIJKLMNOPQRSTUVWXYZab"
        cells = [letters[i:i + 9] for i in range(0, len(letters), 9)]
        row = "<tr>" + "".join(f"<td>{word}</td>" for word in cells) + "</tr>"
        html = """<!doctype html><style>
            @page {size:A4; margin:12mm}
            body {margin:0; font:9.73px/18px 'IBM Plex Mono'}
            table {width:700px; table-layout:fixed; border-collapse:collapse}
            td {padding:3px; border-bottom:1px solid #8ac; background:white}
        </style><table><tbody>""" + row * 930 + "</tbody></table>"
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexMono-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as r:
            pdf = r.render(html)
        self.assertIn(b"/CMapName /FW2", pdf)
        # PDFKit looks up the CID. Other readers use the encoded byte.
        # Both keys must recover the same character for every used glyph.
        aliases = {}
        for obj in pdf.split(b"endobj"):
            header, _, stream = obj.partition(b"stream\n")
            if not stream or b"/FlateDecode" not in header:
                continue
            data = zlib.decompress(stream)
            if b"beginbfchar" in data:
                aliases.update(re.findall(rb"<([0-9A-F]{2})> <([0-9A-F]{4})>", data))
        for cid, char in enumerate(dict.fromkeys(letters), 1):
            for key in (cid, cid + 0x80):
                self.assertEqual(aliases[f"{key:02X}".encode()], f"{ord(char):04X}".encode())
        text = subprocess.run(["pdftotext", "-raw", "-", "-"], check=True,
                              input=pdf, capture_output=True).stdout
        self.assertEqual(b"".join(text.split()), letters.encode() * 930)

    @unittest.skipUnless(os.environ.get("FOLIWARP_MONO_FONT") and
                         os.environ.get("FOLIWARP_MONO_FAMILY"),
                         "requires a fixed-pitch text font and its CSS family")
    def test_row_replay_decodes_entities_before_matching_the_template(self):
        family = os.environ["FOLIWARP_MONO_FAMILY"]
        head = f"""<!doctype html><style>
            @page {{size:A4; margin:5px 5px 1010px}}
            body {{margin:0; font:9px/17px '{family}'}}
            table {{border-collapse:collapse; table-layout:fixed; width:744px}}
            td {{padding:2px; border-bottom:1px solid #617; background:#def}}
            td.value {{width:400px}}
            </style><table><tbody>"""
        # Exact key capacity, one byte either side, multi-byte characters,
        # numeric references, an encoded delimiter and a blank cell.
        rows = "".join(
            f'<tr><td class="value">{"X" * (60 + i % 3)}{i:03}</td>'
            f'<td>É&amp;{i:03}</td><td>&lt;&#{48 + i % 10};</td><td></td></tr>'
            for i in range(160)
        )
        html = head + rows + "</tbody></table>"
        with foliwarp.Renderer(os.environ["FOLIWARP_MONO_FONT"],
                                library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            self.assertEqual(renderer.render(html), renderer.render(
                html.replace("<tbody>", "<tbody >")))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_running_header_reuses_rules_not_counter_values(self):
        html = """<!doctype html><style>
            @page { size:400px 300px; margin:40px; --pagedjs-margin-top:70px !important;
                @top-center { content:element(head) }
            }
            header { position:running(head) }
            .pagedjs_pagebox .pagedjs_margin-top-center { align-items:flex-end }
            .num::before { content:"Page " counter(page) " of " counter(pages) }
            section { height:165px; break-inside:avoid }
        </style><header><div class=num></div></header>"""
        for count in (12, 3, 12):
            pdf = self.renderer.render(html + "<section>Body</section>" * count, paged_js=True)
            text = subprocess.check_output(["pdftotext", "-", "-"], input=pdf).decode()
            pages = [" ".join(page.split()) for page in text.split("\f") if page.strip()]
            self.assertEqual(pages, [f"Page {i} of {count} Body" for i in range(1, count + 1)])

    def test_repeated_margins_preserve_individual_page_counters(self):
        import re
        import zlib

        # Two static boxes followed by one changing box. Only the
        # identical prefix of complete boxes may use the same object.
        html = """<!doctype html><style>
            @page { size: A4; margin: 60px;
                @top-left { font-size: 8px; content: "Engineering schedule, verified quantities,
                    building materials, measurements, floors, spans, grades and specifications"; }
                @bottom-left { font-size: 8px; content: "Archive copy. Shipment list.
                    Document status and revisions recorded. Comments separately filed."; }
                @bottom-right { content: "Sheet " counter(page); }
            }
            section + section { break-before: page }
        </style>""".replace("\n", " ")
        pdf = self.renderer.render(html + "<section>Item</section>" * 22)
        refs = re.findall(rb"/Contents \[(\d+) 0 R (\d+) 0 R (\d+) 0 R\]", unpack_dictionaries(pdf))
        self.assertGreaterEqual(len(refs), 20)
        self.assertEqual(len({margin for _, margin, _ in refs}), 1)
        tails = []
        for _, _, ref in refs:
            stream = pdf.split(b"\n" + ref + b" 0 obj\n", 1)[1].split(b"stream\n", 1)[1]
            tails.append(zlib.decompress(stream))
        self.assertEqual(len(set(tails)), len(refs))

    @unittest.skipUnless(os.environ.get("FOLIWARP_PLEX_DIR"),
                         "requires the regular IBM Plex Mono test font")
    def test_positioned_digits_reuse_only_complete_counter_operations(self):
        import re
        import zlib
        from pathlib import Path

        # Three stable margin boxes and a changing page counter. Cross
        # both digit boundaries, with changing prices in the body.
        html = """<!doctype html><style>
          @page { size:A4; margin:40px;
            @top-left {font:7.43px 'IBM Plex Mono';content: "Draft schedule for the accounting team, final revision."; }
            @top-right {font:7.43px 'IBM Plex Mono';content: "Contact the accounts team if you need to correct a line item."; }
            @bottom-left {font:7.43px 'IBM Plex Mono';content: "Do check your documentation carefully before use."; }
            @bottom-right {font:9.6px 'IBM Plex Mono';content: "Sheet " counter(page) " of " counter(pages); }
          }
          body {margin:0;font:9.73px/16px 'IBM Plex Mono'}
          table {width:100%;table-layout:fixed;border-collapse:collapse}
          td {padding:1px;border-bottom:1px solid #ccc}
          td:nth-child(even) {background:#def}
          </style><table><tbody>"""
        rows = "".join(f"<tr><td>{i:05d}</td><td>{i % 7:02d}.04</td></tr>"
                       for i in range(5700))
        face = Path(os.environ["FOLIWARP_PLEX_DIR"]) / "IBMPlexMono-Regular.ttf"
        with foliwarp.Renderer(str(face), library=os.environ["FOLIWARP_LIBRARY"]) as r:
            pdf = r.render(html + rows + "</tbody></table>")

        def decode(ref):
            obj = pdf.split(b"\n" + ref + b" 0 obj\n", 1)[1]
            header, body = obj.split(b"stream\n", 1)
            length = int(re.search(rb"/Length (\d+)", header)[1])
            if b"/FlateDecode" in header:
                return zlib.decompress(body[:length])
            self.assertLessEqual(length, 96)
            return body[:length]

        pages = re.findall(rb"/Contents \[([^\]]+)\]", unpack_dictionaries(pdf))
        pieces = [re.findall(rb"(\d+) 0 R", p)[2:] for p in pages]
        self.assertGreater(sum(len(p) == 2 for p in pieces), 70)
        self.assertGreater(sum(len(p) == 3 for p in pieces), 5)
        self.assertLess(len(set(ref for p in pieces for ref in p)), len(pieces))
        numbers = []
        for p in pieces:
            parts = list(map(decode, p))
            for left, right in zip(parts, parts[1:]):
                self.assertTrue(left.endswith(b"Tj\n"))
                self.assertRegex(right, rb"^[0-9.]+ 0 Td<")
            numbers.append(b"".join(parts))
        self.assertEqual(len(numbers), len(set(numbers)))

    def test_shared_print_transform_stops_at_an_inner_clip(self):
        import re
        import zlib

        html = """<!doctype html><style>
            @page {size:A4; margin:0}
            body {margin:0}
            p {margin:0; background:#aeb}
            aside {overflow:hidden; height:14px; width:40px}
        </style><p>Hello</p><p>World</p><aside><p>Truncate</p></aside><p>Again</p>"""
        pdf = self.renderer.render(html, paged_js=True)
        pages = []
        for obj in pdf.split(b"endobj"):
            header, _, body = obj.partition(b"stream\n")
            if body and b"/FlateDecode" in header:
                data = zlib.decompress(body)
                if b" Tm" in data:
                    pages.append(data)
        self.assertEqual(len(pages), 1)
        ops = pages[0]
        self.assertEqual(ops.splitlines().count(b"q"), ops.splitlines().count(b"Q"))
        # The two leading paragraphs share the first page clip and matrix.
        # The nested clip must be restored before the final paragraph.
        parts = re.split(rb"W\* n\n3\.125 0 0 3\.125 0 0 cm\n", ops)
        self.assertEqual([part.count(b" Tm") for part in parts], [0, 3, 1])
        self.assertIn(b"\nW\nn\n", parts[1])

    def test_rtl_print_clip_keeps_fractional_width(self):
        import re
        import zlib

        pdf = self.renderer.render("""<!doctype html><html dir="rtl"><style>
            @page { size:A5; margin:10mm }
            body { margin:0 }
            aside { width:137px; height:41px; background:#364 }
        </style><aside></aside>""")
        streams = re.findall(rb"\bstream\r?\n(.*?)\r?\nendstream", pdf, re.S)
        content = b"".join(zlib.decompress(data) if data.startswith(b"x") else data
                           for data in streams)
        # Chrome 159 mirrors a 484px layout area, but clips to 483 13/16px.
        path = re.search(rb"([\d.]+) [\d.]+ m\s+([\d.]+) [\d.]+ l[^W]+W\*?\s+n", content)
        self.assertIsNotNone(path)
        left, right = map(float, path.groups())
        self.assertAlmostEqual(left, 28.03125, places=3)
        self.assertAlmostEqual(right - left, 483.8125 * .75, places=3)

    def test_first_page_margins_and_rounded_border_origin(self):
        # A paint-only probe. These three sheets contain only Flate page
        # streams, with no fonts, images or external resources.
        import re
        import zlib

        pdf = self.renderer.render("""<!doctype html><style>
            @page { size:A4; margin:60px 50px 80px }
            @page:first { margin:20px 50px 70px }
            body { margin:0 }
            div { break-before:page; box-sizing:border-box; width:150px;
                  height:36px; border:2px solid #102441; background:#207a41;
                  border-radius:70px }
            div:first-child { break-before:auto }
        </style><div></div><div></div><div></div>""")
        # Chrome 159 uses 1033px on page one and 983px on page two.
        # The next page starts at (60 - 1033 - 983) * 3.125 device units.
        matrix = b"3.125 0 0 3.125 156.25 -6112.5 cm"
        streams = re.findall(rb"\bstream\r?\n(.*?)\r?\nendstream", pdf, re.S)
        content = next((s for data in streams
                        if matrix in (s := zlib.decompress(data))), None)
        self.assertIsNotNone(content)
        self.assertIn(b"1 2034 m", content)

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_decorated_paragraph_break(self):
        # Two lines and both insets occupy 52px. At 248 + 1/64 the
        # text still fits on page one, but its end padding no longer does.
        for gap, lines, avoid, split in [
            (247.984375, 2, "auto", 2),
            (248, 2, "auto", 2),
            (248.015625, 2, "auto", 1),
            (254, 2, "auto", 1),
            (254.015625, 2, "auto", 0),
            (248.015625, 2, "avoid", 0),
            (208.015625, 4, "auto", 2),
        ]:
            with self.subTest(gap=gap, lines=lines, avoid=avoid):
                words = ["AA", "BB", "CC", "DD"][:lines]
                pdf = self.renderer.render(f"""<!doctype html><style>
                    @page {{ size:300px 300px; margin:0 }}
                    body {{ margin:0; font:14px/20px Arial }}
                    section {{ padding:6px 0; border-left:2px solid black;
                               margin-bottom:8px; break-inside:{avoid} }}
                    </style><div style="height:{gap}px">start</div>
                    <section>{"<br>".join(words)}</section><div>next</div>""")
                text = subprocess.check_output(
                    ["pdftotext", "-layout", "-", "-"], input=pdf).decode()
                self.assertEqual([page.split() for page in text.rstrip().split("\f")],
                                 [["start"] + words[:split], words[split:] + ["next"]])

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_page_margin_leading_is_inherited_from_root(self):
        import re

        def position(css, declaration=""):
            pdf = self.renderer.render(f"""<!doctype html><style>
                @page {{ size:A4; margin:15mm;
                         @top-left {{ content:"Marker"; font-family:Arial;
                                     font-size:7pt; {declaration} }} }}
                body {{ margin:0 }} {css}
                </style><p>Body</p>""")
            text = subprocess.check_output(
                ["pdftotext", "-bbox", "-", "-"], input=pdf)
            return float(re.search(rb'yMin="([^"]+)"[^>]+>Marker<', text)[1])

        normal = position("")
        self.assertEqual(position("body { line-height:1.28 }"), normal)
        self.assertEqual(position("div { line-height:1.28 }"), normal)
        self.assertEqual(position("html { line-height:1.28 } body { line-height:normal }"),
                         position("", "line-height:1.28"))

    def test_repetitive_shadow_preserves_jpeg(self):
        import re
        import zlib

        pdf = self.renderer.render("""<!doctype html><style>
            @page { size:A4; margin:0 }
            body { margin:40px }
            div { width:300px; height:180px; background:white;
                  box-shadow:0 4px 10px #222 }
            </style><div></div>""")
        masks = re.findall(rb"/Filter\s*\[\s*/FlateDecode\s*/DCTDecode\s*\]"
                           rb"[^>]*>>\s*stream\r?\n(.*?)\r?\nendstream", pdf, re.S)
        self.assertTrue(masks)
        for mask in masks:
            jpeg = zlib.decompress(mask)
            self.assertEqual(jpeg[:2], b"\xff\xd8")
            self.assertEqual(jpeg[-2:], b"\xff\xd9")
            self.assertLess(len(mask), len(jpeg))

    def test_concurrent_rendering(self):
        docs = [f"<p>Invoice {n} · café</p>" for n in range(8)]
        expected = [self.renderer.render(doc) for doc in docs]
        self.assertEqual(len(set(expected)), len(docs))
        self.assertTrue(all(pdf.startswith(b"%PDF-") for pdf in expected))
        with ThreadPoolExecutor(max_workers=4) as pool:
            self.assertEqual(list(pool.map(self.renderer.render, docs * 8)), expected * 8)

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_unicode_maps_survive_reuse_and_eviction(self):
        # Equal-length subsets can assign the same CIDs to different text.
        # Cross the worker cache capacity, then revisit both ends.
        import re
        import zlib
        alphabet = "ABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789"
        for letter in alphabet + alphabet[::-1]:
            text = "Code" + letter
            pdf = self.renderer.render(f"<p>{text}</p>")
            ref = re.search(rb"/ToUnicode (\d+) 0 R", unpack_dictionaries(pdf)).group(1)
            head, _, stream = pdf.split(b"\n" + ref + b" 0 obj", 1)[1].partition(b"stream\n")
            self.assertIn(b"/FlateDecode", head)
            self.assertIn(b"begincmap", zlib.decompress(stream))
            result = subprocess.run(
                ["pdftotext", "-", "-"], input=pdf, capture_output=True, check=True
            )
            self.assertEqual(result.stdout.decode("utf-8").strip(), text)

    def test_system_catalog_keeps_document_faces_private(self):
        # A page-margin box constructs a second document on the same worker.
        with open(os.environ["FOLIWARP_FONT"], "rb") as source:
            payload = base64.b64encode(source.read()).decode("ascii")
        face = ("<style>@font-face{font-family:LocalTest;"
                f"src:url(data:font/ttf;base64,{payload})" + "}</style>")
        body = """<style>
            @page { margin:30px; @top-center { content:"•"; font-family:LocalTest, Bullet } }
            body { font:20px LocalTest, Bullet }
        </style><ul><li>• • •</li></ul>"""
        with foliwarp.Renderer(library=os.environ["FOLIWARP_LIBRARY"]) as renderer:
            before = renderer.render(body)
            custom = renderer.render(face + body)
            self.assertNotEqual(before, custom)
            self.assertEqual(renderer.render(body), before)
            self.assertEqual(renderer.render(face + body), custom)

    def test_cover_jpeg_keeps_viewer_sampling(self):
        # An 8 by 8 grayscale ramp. Chrome 159 embeds the original JPEG and
        # leaves interpolation at the PDF default even when enlarged.
        src = (
            "/9j/4AAQSkZJRgABAQAAAQABAAD/2wBDAAMCAgMCAgMDAwMEAwMEBQgFBQQEBQoHBwYIDAoM"
            "DAsKCwsNDhIQDQ4RDgsLEBYQERMUFRUVDA8XGBYUGBIUFRT/wAALCAAIAAgBAREA/8QAFAAB"
            "AAAAAAAAAAAAAAAAAAAABv/EABcQAAMBAAAAAAAAAAAAAAAAAAAJRYL/2gAIAQEAAD8AKLbl"
            "5P/Z"
        )
        pdf = self.renderer.render(
            f'<img style="width:160px;height:80px;object-fit:cover" '
            f'src="data:image/jpeg;base64,{src}">'
        )
        self.assertIn(b"/DCTDecode", pdf)
        self.assertNotRegex(pdf, rb"/Interpolate\s+true")

    def test_caption_preserves_table_selector(self):
        def caption(selector):
            return self.renderer.render(
                '<!doctype html><style>table{width:100%;margin-top:10px}'
                + selector + '{text-align:left;font-size:16px;font-weight:700;margin-bottom:5px}'
                '</style><table class="prices"><caption>Heading</caption>'
                '<tr><td>Product</td></tr></table>'
            )
        self.assertTrue(caption("caption") == caption("table.prices > caption"))

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_positioned_table_header_keeps_its_own_grid(self):
        from xml.etree import ElementTree as ET

        css = """<!doctype html><style>
            @page{size:400px 400px;margin:0}
            body{margin:0;font:16px/20px Arial}
            table{border-collapse:collapse;position:relative;width:320px;top:60px}
            thead{display:table;position:absolute;left:0;top:-36px;width:100%;table-layout:fixed}
            th,td{padding:4px;text-align:left}
            </style>"""
        head = "<thead><tr><th>First<th>Second"
        body = "<tbody><tr><td>Main<td>A<tr><td>Next<td>B</table>"

        def words(section):
            pdf = self.renderer.render(css + "<table>" + section + body)
            xml = subprocess.check_output(["pdftotext", "-bbox", "-", "-"], input=pdf)
            return {w.text: (float(w.attrib["xMin"]), float(w.attrib["yMin"]))
                    for w in ET.fromstring(xml).findall(".//{*}word")}

        baseline, actual = words(""), words(head)
        self.assertEqual(set(actual), set(baseline) | {"First", "Second"})
        for word in baseline:
            self.assertEqual(actual[word], baseline[word])
        self.assertAlmostEqual(actual["Second"][0] - actual["First"][0], 120)
        self.assertAlmostEqual(actual["Main"][1] - actual["First"][1], 27)

    @unittest.skipUnless(shutil.which("pdftotext"), "requires Poppler")
    def test_materialized_sheet_counters_use_computed_values(self):
        html = """<!doctype html><style>
            @page{size:400px 400px;margin:0}
            body{margin:0;font:16px/20px Arial}
            .pagedjs_pages{counter-reset:page 3 pages var(--total)}
            .pagedjs_page{counter-increment:page var(--step,2);break-after:page}
            .hide{display:none;counter-increment:page 40}
            .label::before{content:"Page " counter(page) " of " counter(pages)}
            .pagedjs_sheet > footer .slot::after{display:block;
                content:"Sheet " counter(page) " of " counter(pages)}
            </style><div class=pagedjs_pages style="--total:17">"""
        sheet = """<div class=pagedjs_sheet><div class=label></div>
            <div class=hide></div><footer><div class=slot></div></footer></div></div>"""
        html += '<div class=pagedjs_page>' + sheet
        html += '<div class=pagedjs_page style="--step:4">' + sheet + '</div>'
        for mode in (False, True):
            with self.subTest(paged_js=mode):
                pdf = self.renderer.render(html, paged_js=mode)
                text = subprocess.check_output(["pdftotext", "-", "-"], input=pdf)
                self.assertEqual([p.split() for p in text.split(b"\f") if p.strip()],
                                 [f"Page {i} of 17 Sheet {i} of 17".encode().split()
                                  for i in (5, 9)])

    def test_column_relayout_keeps_resolved_height_inside_clipped_grid(self):
        # The outer grid reserves 340px. Resolving the column height twice
        # shortens the clip and hides the footer even though it extracts.
        template = """<!doctype html><style>
            @page{size:400px 400px;margin:0}body{margin:0;font:16px/20px Arial}
            main{display:grid;grid-template-rows:340px 60px;height:400px;overflow:hidden}
            section{height:100%}
            article{column-width:400px;margin-top:44px;height:HEIGHT;background:#dedeee}
            article div{height:252px}footer{background:#dfa;padding-top:30px}
            </style><main><section><article><div>Body</div></article></section>
            <footer>Footer</footer></main>"""

        def render(height):
            return self.renderer.render(template.replace("HEIGHT", height))

        self.assertTrue(render("calc(100% - 44px)") == render("296px"))
        self.assertTrue(render("auto") != render("296px"))

    def test_reusing_print_rules_keeps_local_breaks(self):
        # Make the walk eligible for rule reuse without changing the cascade.
        extra = "".join(f".unused{i}{{break-after:page}}" for i in range(10))
        rows = "".join(f'<div class="line">{i}</div>' for i in range(160))
        rules = ".line:last-child{break-before:page}#cut{break-before:page}"
        body = (rows + '<div class="line" id="cut">A</div>'
                '<div class="line">B</div><div class="line" style="break-before:page">C</div>'
                '<div class="line">D</div><div class="line">E</div>')

        def render(css):
            return self.renderer.render(
                "<!doctype html><style>@page{size:400px 400px;margin:0}"
                "body{margin:0;font:12px/14px Arial}" + css + "</style>" + body)

        reference = render(rules)
        self.assertTrue(render(rules + extra) == reference)
        self.assertTrue(render(extra) != reference)
        # A subject can match differently after a different sibling.
        adjacent = "#cut + .line{break-before:page}"
        self.assertTrue(render(rules + adjacent) == render(rules + extra + adjacent))
        self.assertTrue(render(rules + adjacent) != reference)

    def test_caption_cascade_across_stylesheets(self):
        def render(styles):
            return self.renderer.render(
                "<!doctype html>" + styles
                + '<table class="prices"><caption>Heading</caption>'
                '<tr><td>Product</td></tr></table>'
            )

        base = "<style>caption{text-align:right}</style>"
        override = "<style>table.prices > caption{text-align:left}</style>"
        decor = "<style>table > caption{background-color:#fac878;padding-left:10px}</style>"
        reference = render(
            "<style>caption{text-align:left;background-color:#fac878;padding-left:10px}</style>"
        )
        self.assertTrue(render(override + base + decor) == reference)
        self.assertTrue(render(base + override + decor) == reference)
        self.assertTrue(render(base + override) != reference)

    def test_rowspan_does_not_double_shared_borders(self):
        for border, sheet in [(1, 260), (2, 268), (3, 276)]:
            html = (
                f"<!doctype html><style>@page{{size:320px {sheet}px;margin:0}}"
                "body{margin:0;font:12px/15.5px Arial}"
                "table{border-collapse:collapse;width:100%}"
                f"td{{padding:4.5px;border:{border}px solid #234}}"
                "thead td{border-color:#036;background:#eee}</style>"
                "<table><thead><tr><td colspan=2>Heading</td></tr></thead>"
                "<tbody><tr><td rowspan=2>A</td><td>B</td></tr><tr><td>C</td></tr>"
                + "<tr><td>D</td><td>E<br>F</td></tr>" * 4
                + "</tbody></table>End"
            )
            with self.subTest(border=border):
                self.assertRegex(unpack_dictionaries(self.renderer.render(html)), rb"/Count\s+1\b")

    def test_print_clip_precedes_the_crossing_cell_transform(self):
        import re
        import zlib

        # Chrome 159 prints this A4 page with a fractional 300 dpi
        # content area. The last collapsed rule extends past that area.
        for width, expected in [("300px", 0), ("100%", 1)]:
            with self.subTest(width=width):
                html = """<!doctype html><style>
                    @page {size:A4; margin:16mm}
                    body {margin:0; font:13px/18px Arial}
                    table {border-collapse:collapse; table-layout:fixed}
                    td {padding:3px; border-bottom:1px solid #abc}
                </style>""" + f'<table style="width:{width}">' + (
                    "<tr><td>One</td><td>Two</td></tr>" * 2 + "</table>")
                clips = 0
                for obj in self.renderer.render(html).split(b"endobj"):
                    head, _, data = obj.partition(b"stream\n")
                    if not data or b"/FlateDecode" not in head:
                        continue
                    ops = zlib.decompress(data)
                    clips += len(re.findall(
                        rb"187\.5 187\.5 2102\.3926 3129\.9316 re\s+W\*\s+n\s+"
                        rb"q\s+3\.125 0 0 3\.125 187\.5 187\.5 cm", ops))
                self.assertEqual(clips, expected)

    def test_repeated_header_fill_snaps_at_the_resumed_body_edge(self):
        import re
        import zlib

        # The half-pixel spacer changes the original header's snap phase.
        # Chrome paints the full cell under the collapsed bottom border
        # when the header is repeated at the top of a new fragmentainer.
        for spacer, first_height in [(8, 25), (8.5, 24)]:
            with self.subTest(spacer=spacer):
                html = """<!doctype html><style>
                    @page {size:A4; margin:16mm}
                    body {margin:0; font:13px/18px Arial}
                    table {width:300px; border-collapse:collapse}
                    th,td {padding:3px; border-bottom:1px solid #abc}
                    th {background:#e1edf3}
                </style>""" + f'<div style="height:{spacer}px"></div>'
                html += "<table><thead><tr><th>Item</th></tr></thead><tbody>"
                html += "<tr><td>Line</td></tr>" * 90 + "</tbody></table>"
                pdf = self.renderer.render(html)
                heights = []
                for obj in pdf.split(b"endobj"):
                    head, _, stream = obj.partition(b"stream\n")
                    if stream and b"/FlateDecode" in head:
                        heights.extend(int(h) for h in re.findall(
                            rb"0\.8824 0\.9294 0\.9529 rg\s+0 \d+ 300 (\d+) re",
                            zlib.decompress(stream),
                        ))
                self.assertEqual(heights, [first_height, 25, 25])

    def test_repeated_footer_reserves_row_space(self):
        def render(footer_rule):
            return self.renderer.render(
                "<!doctype html><style>@page{size:320px 160px;margin:0}"
                "body{margin:0;font:12px/16px Arial}table{border-spacing:0}"
                "td{padding:0;line-height:28px}thead td,tfoot td{line-height:20px}"
                + footer_rule + "</style><table><thead><tr><td>Heading</td></tr></thead>"
                "<tbody>" + "".join(f"<tr><td>Row {i}</td></tr>" for i in range(13))
                + "</tbody><tfoot><tr><td>Sum</td></tr></tfoot></table>End"
            )

        # With both bands, only four full rows fit. Resetting the footer
        # to auto leaves room for a fifth row on each preceding page.
        self.assertRegex(unpack_dictionaries(render("")), rb"/Count\s+4\b")
        self.assertRegex(unpack_dictionaries(render("tfoot{break-inside:auto}")), rb"/Count\s+3\b")

    def test_page_breaks_include_table_captions(self):
        def render(side, rule):
            return self.renderer.render(
                '<!doctype html><style>@page{size:320px 160px;margin:0}'
                'body{margin:0;font:12px/16px Arial}table{border-spacing:0;width:100%}'
                'caption{caption-side:' + side + '}td{padding:0;height:24px}'
                + rule + '</style><div class="lead" style="height:28px">Lead</div>'
                '<table><caption>Title</caption><tr><td>A</td></tr>'
                '<tr><td>B</td></tr><tr><td>C</td></tr></table><div class="end">End</div>'
            )

        for side, table_rule, neighbor_rule in [
            ("top", "table{break-before:page}", ".lead{break-after:page}"),
            ("bottom", "table{break-after:page}", ".end{break-before:page}"),
        ]:
            with self.subTest(side=side):
                pdf = render(side, table_rule)
                self.assertTrue(pdf == render(side, neighbor_rule))
                self.assertTrue(pdf != render(side, ""))

    def test_float_margin_does_not_move_paragraphs(self):
        def text(margin):
            return self.renderer.render(
                '<!doctype html><style>body{margin:0;font-size:14px;line-height:20px}'
                'aside{float:left;width:84px;height:105px;margin:' + margin + '}'
                'p{margin:0}</style><div><aside></aside><p>First line</p>'
                '<p>Second line</p><div style="clear:both"></div></div><div>After</div>'
            )
        self.assertTrue(text("0 12px 8px 5px") != text("0 36px 8px 5px"))
        # An invisible float with an unchanged margin box excludes the same area.
        self.assertTrue(text("0 12px 8px 5px") == text("2px 12px 6px 5px"))

    def test_error_recovery(self):
        with self.assertRaises(foliwarp.RenderError):
            foliwarp.Renderer("missing-font-file.ttf", library=os.environ["FOLIWARP_LIBRARY"])
        with self.assertRaises(ValueError):
            self.renderer.render("é" * (8 * 1024 * 1024))
        with self.assertRaises(TypeError):
            self.renderer.render(b"bytes")
        with self.assertRaises(TypeError):
            copy.copy(self.renderer)
        self.assertTrue(self.renderer.render("<p>ok</p>", paged_js=True).startswith(b"%PDF-"))

    def test_shutdown_during_render(self):
        entered, resume = Event(), Event()
        call = foliwarp._call

        def pause(*args):
            entered.set()
            self.assertTrue(resume.wait(5))
            return call(*args)

        with patch.object(foliwarp, "_call", pause), ThreadPoolExecutor(2) as pool:
            pdf = pool.submit(self.renderer.render, "<p>ok</p>")
            self.assertTrue(entered.wait(5))
            closing = pool.submit(self.renderer.close)
            try:
                with self.renderer._condition:
                    self.assertTrue(self.renderer._condition.wait_for(
                        lambda: self.renderer._closed, timeout=1))
                self.assertFalse(closing.done())
                with self.assertRaises(RuntimeError):
                    self.renderer.render("closed")
            finally:
                resume.set()
            self.assertTrue(pdf.result().startswith(b"%PDF-"))
            closing.result()
        self.renderer.close()


if __name__ == "__main__":
    unittest.main()
