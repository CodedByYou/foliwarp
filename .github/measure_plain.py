"""Measure the separate release gate without conflating it with binding tests."""
import os
import re
import subprocess
import sys

subprocess.run(["pdftotext", "-v"], check=True)
result = subprocess.run([sys.executable, "bindings/python/check_arabic.py", "--require-plain"],
                        stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
log = result.stdout.decode("utf-8", errors="replace")
if log.count("Ran 1 test") != 2 or "ERROR:" in log:
    sys.exit(log)
failures = re.findall(r"^FAIL: .*\(plain_page=(\d+)\)", log, re.MULTILINE)
if log.count("FAIL: ") != len(failures) or bool(result.returncode) != bool(failures):
    sys.exit(log)
message = f"Unmodified plain pdftotext matched {38-len(failures)}/38 Arabic samples."
print(message)
if failures:
    print("::warning::Release blocked. " + message)
    print("Failed page numbers across the two faces", failures)
with open(os.environ["GITHUB_STEP_SUMMARY"], "a", encoding="utf-8") as summary:
    summary.write(message + (" Release blocked." if failures else "") + "\n")
