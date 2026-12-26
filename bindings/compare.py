"""Compare fresh processes and warm shared handles on macOS. Run after building both wrappers."""
import argparse
import json
import math
import os
from pathlib import Path
import shutil
from statistics import median
import tempfile
import time

ROOT = Path(__file__).resolve().parents[1]
parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--release", type=Path, default=ROOT/"target/release")
parser.add_argument("--go", type=Path, default=ROOT/"target/go-check")
parser.add_argument("--output", type=Path, default=ROOT/"target/comparison.json")
parser.add_argument("--font", action="append", default=[])
args = parser.parse_args()
fonts = args.font or [f"/System/Library/Fonts/Supplemental/Arial{weight}.ttf" for weight in ("", " Bold")]
cli = [args.release.resolve()/"foliwarp"]
hosts = {"Go": [args.go.resolve()],
         "C#": [shutil.which("dotnet"), ROOT/"bindings/dotnet/Smoke/bin/Release/net10.0/Smoke.dll"]}
results = {}


def measure(command):
    cmd = list(map(str, command))
    with tempfile.TemporaryFile() as capture:
        actions = [(os.POSIX_SPAWN_DUP2, capture.fileno(), 1)]
        start = time.perf_counter()
        pid = os.posix_spawn(cmd[0], cmd, os.environ, file_actions=actions)
        _, status, usage = os.wait4(pid, 0)
        wall = (time.perf_counter() - start) * 1000
        if status:
            raise RuntimeError(f"{Path(cmd[0]).name} failed with status {status}")
        capture.seek(0)
        data = capture.read()
    return dict(elapsed=wall, cpu=1000*(usage.ru_utime + usage.ru_stime),
                rss=usage.ru_maxrss/1048576), data


def record(key, result):
    results.setdefault(key, []).append(result)


def summary():
    print("case | p50 ms | p95 ms | PDFs/s | CPU ms/PDF | peak MiB", flush=True)
    for key, rows in results.items():
        samples = sorted(t for r in rows for t in r.get("times", [r["elapsed"] / r["count"]]))
        print(key, *(f"{v:.3f}" for v in (
            median(samples), samples[math.ceil(.95*len(samples))-1],
            median(r["count"]*1000/r["elapsed"] for r in rows),
            median(r["cpu"]/r["count"] for r in rows), median(r["rss"] for r in rows)
        )), sep=" | ", flush=True)
    args.output.write_text(json.dumps(results))


def fixtures(root, long):
    template = (ROOT/"examples/invoice.html").read_text()
    if long:
        first = template.index("<tbody>")+len("<tbody>")
        last = template.index("</tbody>")
        template = template[:first] + "".join(
            f"<tr><td>Item {n}</td><td>1</td><td>$1.00</td></tr>" for n in range(1,65)
        ) + template[last:].replace("$2.50", "$64.00")
    docs = []
    for i in range(16):
        path = root / f"{i:02}.html"
        path.write_text(template.replace("001", f"{i+1:03}"))
        docs.append(path)
    # Produce the independent reference in a fresh CLI process per document.
    for doc in docs:
        measure(cli + [doc, doc.with_suffix(".pdf"), *fonts])
    if len({p.with_suffix(".pdf").read_bytes() for p in docs}) != len(docs):
        raise ValueError("Expected distinct CLI output for each invoice")
    return docs


def fresh(root, docs):
    modes = ["CLI", "Go", "C#"]
    for i in range(32):
        doc = docs[i % len(docs)]
        for name in modes:
            dest = root / "one.out"
            cmd = cli if name == "CLI" else hosts[name]+["one"]
            row, _ = measure(cmd + [doc, dest, *fonts])
            if dest.read_bytes() != doc.with_suffix(".pdf").read_bytes():
                raise ValueError(f"Different cold output from {name}")
            dest.unlink()
            if i >= 2:
                record(name+" cold", dict(row, count=1))
        modes.append(modes.pop(0))


def batches(root, docs, label):
    # Keep disk I/O in the CLI measurement. Use distinct input names.
    with tempfile.TemporaryDirectory() as tmp:
        many = []
        for i in range(128):
            source = docs[i % len(docs)]
            dest = Path(tmp) / f"batch-{i}.html"
            shutil.copyfile(source,dest)
            many.append(dest)
        for _ in range(5):
            with tempfile.TemporaryDirectory() as out:
                sample, _ = measure(cli + ["batch", "-o", out, *fonts, "--", *many])
                for i, src in enumerate(many):
                    if (Path(out)/src.with_suffix(".pdf").name).read_bytes() != docs[i%len(docs)].with_suffix(".pdf").read_bytes():
                        raise ValueError("Different batch output")
                record("CLI batch "+label, dict(sample, count=len(many)))


def warm(root, label):
    for workers in (1, 4, 8):
        for repeat in range(5):
            for name in (list(hosts) if repeat % 2 == 0 else list(reversed(hosts))):
                n = 512 if label == "invoice" else 128
                row, data = measure(hosts[name] + ["check", root, workers, n//workers, *fonts])
                warm_stats = json.loads(data)
                if len(warm_stats["times"]) != n:
                    raise ValueError("Incomplete worker run")
                record(f"{name} {workers}w {label}",dict(warm_stats, rss=row["rss"], count=n))


if __name__ == "__main__":
    if os.uname().sysname != "Darwin":
        raise SystemExit("This benchmark uses macOS peak RSS units")
    for long, label in ((False, "invoice"), (True, "64 rows")):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            docs = fixtures(root, long)
            if not long:
                fresh(root,docs)
            batches(root,docs,label)
            warm(root,label)
            summary()
