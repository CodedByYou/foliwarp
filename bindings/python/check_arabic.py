"""Run the cross-page Arabic integration test using two pinned public fonts."""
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
        # The hinted 2.009 font forms lam-alef as a single glyph. The
        # unhinted 2.013 font also exercises split bases and detached marks.
        older = Path(directory) / "older.ttf"
        url = ("https://raw.githubusercontent.com/notofonts/noto-fonts/"
               "6cfca385c8757fadf537923d59a671116a865d48/"
               "hinted/ttf/NotoSansArabic/NotoSansArabic-Regular.ttf")
        subprocess.run(["curl", "-fsSL", "--retry", "3", url, "-o", str(older)], check=True)
        for version, contents, digest in [
            ("2.013", data, "bd86ca02f087d7f3c3788ba458fb6b73744c7639ed276b8d870dba6def6c40d0"),
            ("2.009", older.read_bytes(), "ceea25b464a656dc3b26849bab9356740401af62aedf1bfa8b7f0d9b75925b1b"),
        ]:
            if hashlib.sha256(contents).hexdigest() != digest:
                sys.exit("Unexpected Arabic test font " + version)
            print("Testing Noto Sans Arabic " + version, flush=True)
            font.write_bytes(contents)
            subprocess.run([
                sys.executable, str(Path(__file__).with_name("test_foliwarp.py")),
                "BindingTests.test_mixed_rtl_source_and_selection_stay_on_their_page", "-v",
            ], env=dict(os.environ, FOLIWARP_ARABIC_FONT=str(font)), check=True)


if __name__ == "__main__":
    main()
