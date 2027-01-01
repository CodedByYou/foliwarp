"""Run the cross-page Arabic integration test using a pinned public font."""
import hashlib
import os
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
from zipfile import ZipFile


def main():
    if not shutil.which("pdftotext"):
        sys.exit("Poppler is required")
    for key in ("FOLIWARP_FONT", "FOLIWARP_LIBRARY"):
        if not Path(os.environ[key]).is_file():
            sys.exit(f"Missing file for {key}")
    with TemporaryDirectory() as directory:
        archive = Path(directory) / "fonts.zip"
        font = Path(directory) / "NotoSansArabic-Regular.ttf"
        url = ("https://github.com/notofonts/arabic/releases/download/"
               "NotoSansArabic-v2.013/NotoSansArabic-v2.013.zip")
        subprocess.run(["curl", "-fsSL", "--retry", "3", url, "-o", str(archive)], check=True)
        with ZipFile(archive) as z:
            data = z.read("NotoSansArabic/unhinted/ttf/" + font.name)
        if hashlib.sha256(data).hexdigest() != "bd86ca02f087d7f3c3788ba458fb6b73744c7639ed276b8d870dba6def6c40d0":
            sys.exit("Unexpected Arabic test font")
        font.write_bytes(data)
        subprocess.run([
            sys.executable, str(Path(__file__).with_name("test_foliwarp.py")),
            "BindingTests.test_mixed_rtl_source_and_selection_stay_on_their_page", "-v",
        ], env=dict(os.environ, FOLIWARP_ARABIC_FONT=str(font)), check=True)


if __name__ == "__main__":
    main()
