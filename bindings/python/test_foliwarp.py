import copy
import os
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

    def test_concurrent_rendering(self):
        docs = [f"<p>Invoice {n} · café</p>" for n in range(8)]
        expected = [self.renderer.render(doc) for doc in docs]
        self.assertEqual(len(set(expected)), len(docs))
        self.assertTrue(all(pdf.startswith(b"%PDF-") for pdf in expected))
        with ThreadPoolExecutor(max_workers=4) as pool:
            self.assertEqual(list(pool.map(self.renderer.render, docs * 8)), expected * 8)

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
