"""Collect Rust dependency notices for a locally built native package."""
import json
from pathlib import Path
import subprocess
import sys

metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--offline", "--locked", "--format-version", "1",
    "--filter-platform", sys.argv[2] if len(sys.argv) > 2 else "aarch64-apple-darwin",
]))
seen = set()
with Path(sys.argv[1]).open("w", encoding="utf-8") as out:
    for package in sorted(metadata["packages"], key=lambda item: (item["name"], item["version"])):
        root = Path(package["manifest_path"]).parent
        print(package["name"], package["version"], package.get("license") or "", file=out)
        if package.get("repository"):
            print(package["repository"], file=out)
        licenses = [p for p in root.iterdir() if p.is_file() and
                    p.name.lower().startswith(("license", "licence", "copying", "unlicense", "notice"))]
        if package.get("license_file"):
            licenses.append(root / package["license_file"])
        if package["name"] == "skia-bindings":
            # Prebuilt Skia archives can omit the source checkout.
            license_path = root / "skia/LICENSE"
            if not license_path.is_file():
                license_path = Path(__file__).resolve().parents[1] / "licenses/Skia.txt"
            licenses.append(license_path)
        for path in sorted(licenses):
            text = path.read_text(encoding="utf-8", errors="replace").strip()
            if text and text not in seen:
                print(text, file=out)
                seen.add(text)
        print(file=out)
