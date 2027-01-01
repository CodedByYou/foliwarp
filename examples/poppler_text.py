"""Print the words exposed by Poppler before its plain-text bidi pass.

Usage: python3 examples/poppler_text.py report.pdf
Requires pdftotext on PATH. Preserves whole ActualText spans, including
embedded spaces. Geometric line grouping is not a tagged reading order.
"""
import subprocess
import sys
from pathlib import Path
from xml.etree import ElementTree


def pages(path):
    with subprocess.Popen(
        ["pdftotext", "-bbox-layout", str(Path(path).resolve()), "-"],
        stdout=subprocess.PIPE,
    ) as proc:
        for _, page in ElementTree.iterparse(proc.stdout):
            if page.tag.rsplit("}", 1)[-1] != "page":
                continue
            lines = []
            for line in page.iterfind(".//{*}line"):
                lines.append(" ".join(word.text or "" for word in line.iterfind("{*}word")))
            yield "\n".join(lines)
            page.clear()
        if proc.wait():
            raise SystemExit("pdftotext failed")


if __name__ == "__main__":
    if len(sys.argv) != 2:
        raise SystemExit(__doc__)
    for page_number, text in enumerate(pages(sys.argv[1])):
        if page_number:
            sys.stdout.write("\f")
        print(text)
