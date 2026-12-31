"""Compare Foliwarp and Chromium 159 on the same Windows host.

Run with --browser PATH_TO_CHROME_OR_EDGE --library PATH_TO_NATIVE_DLL.
Requires numpy, pypdfium2 and Windows Arial. Do not reuse another OS's
reference. Equal outlines can have different TrueType hint programs.
"""
import argparse
import hashlib
import os
from pathlib import Path
import re
import subprocess
import tempfile

import numpy as np
import pypdfium2 as pdfium
from foliwarp import Renderer


def cases():
    decorated = "background:#eee;padding:6px;border:3px solid green"
    styles = ["", "background:#f9f9f9", "padding:12px", "border:4px solid blue", decorated]
    contexts = {
        "root": "html{background:#b0c4de}",
        "trans": "html{background:transparent}",
        "contain": "body{contain:paint}",
        "htmlcontain": "html{contain:layout}",
        "wrap": "",
    }
    for name, text in (("single", "Hello"), ("long", " ".join(f"X{i:04}" for i in range(600)))):
        def page(style, outer="", body=text):
            return ("<!doctype html><style>@page{size:320px 336px;margin:15px}"
                    "body{margin:6px;font:12px/16px Arial;" + style + "}" + outer +
                    "</style><body>" + body + "</body>")
        for i, style in enumerate(styles):
            yield f"{name}-{i}-0", page(style)
        for key, outer in contexts.items():
            body = f"<div>{text}</div>" if key == "wrap" else text
            yield f"{key}-{name}-0", page(decorated, outer, body)


def raster(page, dpi):
    bitmap = page.render(scale=dpi / 72)
    try:
        return bitmap.to_numpy().copy()
    finally:
        bitmap.close()


def compare(name, ref, actual):
    with pdfium.PdfDocument(ref) as expected, pdfium.PdfDocument(actual) as produced:
        if len(expected) != len(produced) or not len(expected):
            raise AssertionError(f"{name} page count {len(expected)} vs {len(produced)}")
        for i, (a, b) in enumerate(zip(expected, produced), 1):
            words = a.get_textpage().get_text_bounded().split()
            if not words or words != b.get_textpage().get_text_bounded().split():
                raise AssertionError(f"{name} page {i} text mismatch")
            for dpi in (96, 144, 300, 600):
                left, right = raster(a, dpi), raster(b, dpi)
                if left.shape != right.shape:
                    raise AssertionError(f"{name} page {i} at {dpi} DPI has different dimensions")
                delta = np.count_nonzero(np.any(left != right, axis=2))
                if delta:
                    raise AssertionError(f"{name} page {i} at {dpi} DPI differs by {delta} pixels")
        return len(expected)


def main():
    args = argparse.ArgumentParser(description=__doc__)
    args.add_argument("--browser", required=True, type=Path)
    args.add_argument("--library", required=True, type=Path)
    opts = args.parse_args()
    if os.name != "nt":
        args.error("Run both renderers on Windows")
    fonts = Path(os.environ["SystemRoot"]) / "Fonts"
    paths = [fonts / f"arial{style}.ttf" for style in ("", "bd", "i", "bi")]
    font_id = hashlib.sha256(paths[0].read_bytes()).hexdigest()
    print("Arial SHA-256", font_id)
    count = 0
    with tempfile.TemporaryDirectory() as tmp, Renderer(*paths, library=opts.library.resolve()) as r:
        work = Path(tmp)
        for name, html in cases():
            src = work / (name + ".html")
            dest = src.with_suffix(".pdf")
            src.write_text(html, encoding="utf-8")
            subprocess.run([str(opts.browser.resolve()), "--headless", "--no-first-run",
                            "--disable-background-networking", "--disable-sync",
                            "--disable-component-update", "--no-default-browser-check",
                            f"--user-data-dir={work / 'profile'}", "--no-pdf-header-footer",
                            f"--print-to-pdf={dest}", src.as_uri()], check=True, timeout=45)
            with pdfium.PdfDocument(dest) as doc:
                producer = doc.get_metadata_dict().get("Producer", "")
                if not re.search(r"\bm159\b", producer):
                    raise RuntimeError(f"Expected Chromium 159 PDF, got {producer}")
            count += compare(name, dest, r.render(html))
    if hashlib.sha256(paths[0].read_bytes()).hexdigest() != font_id:
        raise RuntimeError("Arial changed during this comparison")
    print(f"{count} pages at four resolutions passed")


if __name__ == "__main__":
    main()
