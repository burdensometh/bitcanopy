#!/bin/sh
set -eu

bin=${1:-target/debug/bitcanopy}
scratch=$(mktemp -d "${TMPDIR:-/tmp}/bitcanopy-smoke.XXXXXXXX")
trap 'rm -rf -- "$scratch"' EXIT HUP INT TERM

pgm() {
    width=$1
    height=$2
    max=$3
    rows=$4
    destination=$5
    {
        printf 'P5\n%s %s\n%s\n' "$width" "$height" "$max"
        LC_ALL=C awk '{for (i=1; i<=length($0); i++) printf "%c", substr($0,i,1)+0}' "$rows"
    } > "$destination"
}

pgm 9 5 1 fixtures/wide9/low.rows "$scratch/low.pgm"
pgm 9 5 1 fixtures/wide9/high.rows "$scratch/high.pgm"
pgm 9 5 3 fixtures/wide9/expected.rows "$scratch/expected.pgm"
pgm 7 3 3 fixtures/wide9/window.rows "$scratch/expected-window.pgm"

"$bin" pack-masks "$scratch/masks.btc" "$scratch/low.pgm" "$scratch/high.pgm" \
    --band-rows 2 --codec raw --plane-order reverse --details
"$bin" pack-masks "$scratch/stream-masks.btc" "$scratch/low.pgm" "$scratch/high.pgm" \
    --band-rows 2 --codec raw --plane-order reverse --stream
cmp "$scratch/masks.btc" "$scratch/stream-masks.btc"

"$bin" catalog "$scratch/masks.btc" --layout --metrics > "$scratch/catalog.log"
cat "$scratch/catalog.log"
grep -qx 'plane_rows_completed=0' "$scratch/catalog.log"
grep -q 'plan_bands=3 plan_indexed=3 plan_unavailable=0' "$scratch/catalog.log"
"$bin" audit "$scratch/masks.btc" --band 2 --planes --metrics > "$scratch/audit.log"
cat "$scratch/audit.log"
grep -qx 'plane_rows_completed=2' "$scratch/audit.log"
grep -qx 'row_cache_peak=2' "$scratch/audit.log"

"$bin" extract "$scratch/masks.btc" "$scratch/window.pgm" --window 1,1,7,3 --stream --metrics
cmp "$scratch/expected-window.pgm" "$scratch/window.pgm"
"$bin" compare "$scratch/masks.btc" "$scratch/expected.pgm" --window 1,1,7,3
"$bin" repack "$scratch/masks.btc" "$scratch/reband.btc" --band-rows 4 --codec xor-runs
"$bin" extract "$scratch/reband.btc" "$scratch/full.pgm"
cmp "$scratch/expected.pgm" "$scratch/full.pgm"
"$bin" repack "$scratch/masks.btc" "$scratch/reband-fill.btc" --band-rows 3 --fill 0 \
  --coverage "$scratch/reband-coverage.pgm"
"$bin" extract "$scratch/reband-fill.btc" "$scratch/fill-full.pgm"
cmp "$scratch/expected.pgm" "$scratch/fill-full.pgm"

printf '%s\n' 'bitcanopy smoke: all commands and pixel comparisons passed'
