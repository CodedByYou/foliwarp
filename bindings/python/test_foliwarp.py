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


class BindingTests(unittest.TestCase):
    def setUp(self):
        self.renderer = foliwarp.Renderer(os.environ["FOLIWARP_FONT"],
                                         library=os.environ["FOLIWARP_LIBRARY"])
        self.addCleanup(self.renderer.close)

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
        alphabet = "ABCDEFGHIJKL"
        for letter in alphabet + alphabet[::-1]:
            text = "Code" + letter
            pdf = self.renderer.render(f"<p>{text}</p>")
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
                self.assertRegex(self.renderer.render(html), rb"/Count\s+1\b")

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
        self.assertRegex(render(""), rb"/Count\s+4\b")
        self.assertRegex(render("tfoot{break-inside:auto}"), rb"/Count\s+3\b")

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
