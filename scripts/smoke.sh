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
"$bin" repack "$scratch/masks.btc" "$scratch/reband.btc" --band-rows 4 --band-order reverse --codec xor-runs
"$bin" extract "$scratch/reband.btc" "$scratch/full.pgm"
cmp "$scratch/expected.pgm" "$scratch/full.pgm"

# Shallower-depth archiving: a window whose verified samples all fit in two
# bits repacks losslessly and reopens with the same sample bytes.
printf '%s\n' '0123' '3210' '0123' '3210' > "$scratch/shallow.rows"
printf '%s\n' '4123' '3210' '0123' '3210' > "$scratch/overflow.rows"
pgm 4 4 7 "$scratch/shallow.rows" "$scratch/shallow.pgm"
pgm 4 4 7 "$scratch/overflow.rows" "$scratch/overflow.pgm"
"$bin" pack "$scratch/shallow.pgm" "$scratch/shallow.btc" --band-rows 2 --codec raw
"$bin" repack "$scratch/shallow.btc" "$scratch/shallow2.btc" --depth 2 --codec raw \
    > "$scratch/depth.log"
grep -qx 'depth_fit_status=lossless-certified' "$scratch/depth.log"
"$bin" catalog "$scratch/shallow2.btc" > "$scratch/shallow2.catalog"
grep -q 'depth=2' "$scratch/shallow2.catalog"
"$bin" extract "$scratch/shallow2.btc" "$scratch/shallow-back.pgm"
# Headers legitimately differ (P5 maximum 7 -> 3); the sample bytes must match.
tail -c 16 "$scratch/shallow.pgm" > "$scratch/shallow.pix"
tail -c 16 "$scratch/shallow-back.pgm" > "$scratch/shallow-back.pix"
cmp "$scratch/shallow.pix" "$scratch/shallow-back.pix"
head -3 "$scratch/shallow-back.pgm" | grep -qx '3'

# A real high bit fails at the first source coordinate and leaves no archive.
"$bin" pack "$scratch/overflow.pgm" "$scratch/overflow.btc" --band-rows 2 --codec raw
overflow_message=$("$bin" repack "$scratch/overflow.btc" "$scratch/overflow2.btc" --depth 2 --codec raw 2>&1) || true
overflow_status=0
printf '%s\n' "$overflow_message" > "$scratch/overflow.log"
grep -q 'assemble/pixel-range' "$scratch/overflow.log"
grep -q 'x=0 y=0 does not fit depth 2' "$scratch/overflow.log"
[ ! -e "$scratch/overflow2.btc" ]

printf '%s\n' 'bitcanopy smoke: all commands and pixel comparisons passed'
