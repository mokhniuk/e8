#!/usr/bin/env bash
# Compare e8 against common archivers on a directory.
# Usage: bench/bench.sh <label> <dir> [workdir]
# Prints a markdown table: size, ratio, pack time, unpack time, peak memory of each
# (memory = the largest single process, so for `tar | xz` it is the compressor).
set -euo pipefail

label=$1
src=$(cd "$2" && pwd)
work=${3:-${TMPDIR:-/tmp}/e8-bench}
e8=$(cd "$(dirname "$0")/.." && pwd)/target/release/e8
parent=$(dirname "$src")
name=$(basename "$src")

rm -rf "$work" && mkdir -p "$work"
orig=$(du -sk "$src" | awk '{print $1*1024}')
# byte-exact size of file contents (du counts blocks)
orig=$(find "$src" -type f -print0 | xargs -0 stat -f %z | awk '{s+=$1} END {print s}')

now() { perl -MTime::HiRes=time -e 'printf "%.2f", time'; }

# Peak memory (largest single process, MiB) of the command just timed.
peak() { awk '/maximum resident set size/ {printf "%.0f", $1/1048576}' "$work/time.log"; }

row() { # name, archive, compress-cmd, decompress-cmd
  local t0 t1 t2 size m1 m2
  t0=$(now); /usr/bin/time -l bash -c "$3" >/dev/null 2>"$work/time.log"; t1=$(now); m1=$(peak)
  rm -rf "$work/x" && mkdir -p "$work/x"
  t1b=$(now); /usr/bin/time -l bash -c "$4" >/dev/null 2>"$work/time.log"; t2=$(now); m2=$(peak)
  size=$(stat -f %z "$2")
  awk -v n="$1" -v s="$size" -v o="$orig" -v c="$(echo "$t1-$t0" | bc)" -v d="$(echo "$t2-$t1b" | bc)" -v m1="$m1" -v m2="$m2" \
    'BEGIN { printf "| %-22s | %12d | %6.2f%% | %7.2fs | %7.2fs | %6d MiB | %6d MiB |\n", n, s, 100*s/o, c, d, m1, m2 }'
  rm -f "$2"
}

echo "### $label — $name ($(awk -v o="$orig" 'BEGIN{printf "%.1f MiB", o/1048576}'), $(find "$src" -type f | wc -l | tr -d ' ') files)"
echo
echo "| tool                   |   bytes      | ratio   | pack     | unpack   | pack mem   | unpack mem |"
echo "|------------------------|--------------|---------|----------|----------|------------|------------|"
cd "$parent"
row "zip -9"                 "$work/a.zip"  "zip -qr -9 -y '$work/a.zip' '$name'"                          "unzip -q '$work/a.zip' -d '$work/x'"
row "tar + gzip -9"          "$work/a.tgz"  "tar cf - '$name' | gzip -9 > '$work/a.tgz'"                  "tar xzf '$work/a.tgz' -C '$work/x'"
row "tar + zstd -19 --long"  "$work/a.tzs"  "tar cf - '$name' | zstd -q -19 --long=27 -T0 > '$work/a.tzs'" "zstd -dq --long=27 < '$work/a.tzs' | tar xf - -C '$work/x'"
row "tar + xz -9e"           "$work/a.txz"  "tar cf - '$name' | xz -9e -T0 > '$work/a.txz'"               "tar xJf '$work/a.txz' -C '$work/x'"
if command -v 7zz >/dev/null || command -v 7z >/dev/null; then
  z=$(command -v 7zz || command -v 7z)
  row "7z (default, -mx5)"   "$work/a.7z"   "$z a -snl '$work/a.7z' '$name'"                                    "$z x -o'$work/x' '$work/a.7z'"
  row "7z -mx9"              "$work/a.7z"   "$z a -mx9 -snl '$work/a.7z' '$name'"                               "$z x -o'$work/x' '$work/a.7z'"
  # 7z archives written by e8, unpacked by 7-Zip itself
  row "e8 -> .7z (default)" "$work/p.7z"  "'$e8' c '$work/p.7z' '$name'"                               "$z x -o'$work/x' '$work/p.7z'"
  row "e8 -> .7z max"      "$work/p.7z"   "'$e8' c '$work/p.7z' '$name' -m max"                        "$z x -o'$work/x' '$work/p.7z'"
  row "e8 -> .7z ultra"    "$work/p.7z"   "'$e8' c '$work/p.7z' '$name' -m ultra"                      "$z x -o'$work/x' '$work/p.7z'"
fi
row "e8 --mode fast"       "$work/f.e8" "'$e8' c '$work/f.e8' '$name' -m fast"                     "'$e8' x '$work/f.e8' -C '$work/x'"
row "e8 (default)"         "$work/d.e8" "'$e8' c '$work/d.e8' '$name'"                             "'$e8' x '$work/d.e8' -C '$work/x'"
row "e8 --mode max"        "$work/m.e8" "'$e8' c '$work/m.e8' '$name' -m max"                      "'$e8' x '$work/m.e8' -C '$work/x'"
row "e8 --mode ultra"      "$work/u.e8" "'$e8' c '$work/u.e8' '$name' -m ultra"                    "'$e8' x '$work/u.e8' -C '$work/x'"
echo
