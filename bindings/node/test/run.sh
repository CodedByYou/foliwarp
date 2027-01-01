#!/usr/bin/env bash
# Run from the repository root. Keep packages and measured data outside the checkout.
set -euo pipefail
native=$(cd "$1" && pwd)
out=$(mkdir -p "$2" && cd "$2" && pwd)
font=$3
node bindings/node/pack.cjs "$native" "$out"
cp bindings/node/test/{bench.cjs,input.cjs,verify.cjs,types.mts} "$out"
cd "$out"
npm install --offline --ignore-scripts --no-audit --no-fund ./*.tgz
node --expose-gc verify.cjs "$font"
npm install --no-audit --no-fund --ignore-scripts --prefix tools typescript@5.9.3 @types/node@22
tools/node_modules/.bin/tsc --noEmit --strict --module nodenext --typeRoots tools/node_modules/@types --types node types.mts
node bench.cjs "$font" | tee benchmark.jsonl
