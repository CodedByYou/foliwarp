set -eu
python3 generate.py
for doc in invoice table101 orders; do
  node worker.cjs chrome "$doc" 0 probe
  node worker.cjs foliwarp "$doc" 0 probe
done > probes.jsonl
cat probes.jsonl
python3 pixels.py > differences.txt
cat differences.txt
