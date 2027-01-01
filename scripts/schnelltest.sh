#!/bin/bash
# Tests auf einem Rechner mit wenig Kernen: rechnende Teile optimiert bauen, dann die
# Testprogramme nebeneinander, aber höchstens so viele Threads wie halb so viele Kerne. Alles mit
# niedrigem Vorrang, damit der Rechner bedienbar bleibt. Die CI testet weiter unoptimiert.
#   scripts/schnelltest.sh -p woa-radio -p woa-stream     Pakete wie bei cargo test
#   scripts/schnelltest.sh --clippy -p woa-radio          nur Clippy, mit demselben Zwischenspeicher
# CARGO_TARGET_DIR gehört je Arbeitsordner an einen eigenen Platz unter ~/.cache. Braucht jq.
set -euo pipefail
cd "$(dirname "$0")/.."
cfg="$PWD/scripts/schnelltest.toml"
if [ -z "${CARGO_TARGET_DIR:-}" ]; then
  CARGO_TARGET_DIR="$HOME/.cache/cargo-target-$(basename "$PWD")"
  export CARGO_TARGET_DIR
fi
jobs=$(( $(nproc) / 2 )); [ "$jobs" -ge 1 ] || jobs=1

# Tagsüber wartet jemand: volle Leistung, aber nur solange dieses Skript läuft (Linux mit
# power-profiles-daemon). Nachts bleibt der eingestellte Modus. „Ausgeglichen“ braucht je Bau am
# wenigsten Strom, „Energie sparen“ mehr, weil der Bau dort mehr als doppelt so lange dauert.
#   BAU=eilig bzw. BAU=sparsam davor setzt es von Hand.
hour=$(date +%-H)
if [ -z "${BAU:-}" ]; then
  if [ "$hour" -ge 22 ] || [ "$hour" -lt 6 ]; then BAU=sparsam; else BAU=eilig; fi
fi
if [ "$BAU" = eilig ] && command -v powerprofilesctl >/dev/null; then
  powerprofilesctl launch -p performance tail --pid=$$ -f /dev/null 2>/dev/null &
fi

if [ "${1:-}" = "--clippy" ]; then
  shift
  exec nice -n 10 cargo --config "$cfg" clippy "$@" --all-targets -- -D warnings
fi

out=$(mktemp -d); trap 'rm -rf "$out"' EXIT
nice -n 10 cargo --config "$cfg" test --no-run --message-format=json-render-diagnostics "$@" >"$out/build.json"
jq -r 'select(.executable != null and .profile.test) | "\(.executable)\t\(.manifest_path)"' "$out/build.json" >"$out/list"
# cargo nennt den Tests die gebauten Programme so in der Umgebung.
jq -r 'select(.executable != null and (.profile.test | not)) | "CARGO_BIN_EXE_\(.target.name)=\(.executable)"' \
  "$out/build.json" >"$out/env"
[ -s "$out/list" ] || { echo "schnelltest: keine Testprogramme gebaut"; exit 1; }

run_one() {
  bin=${1%%$'\t'*}; dir=$(dirname "${1#*$'\t'}"); name=$(basename "$bin"); log="$2/$name.log"
  # Diese Tests warten fast nur und stehen sich nicht im Weg.
  case "$name" in background-*) threads=6 ;; *) threads=1 ;; esac
  start=$SECONDS; rc=0; mapfile -t vars <"$2/env"
  (cd "$dir" && env "${vars[@]}" CARGO_MANIFEST_DIR="$dir" nice -n 10 "$bin" --test-threads=$threads >"$log" 2>&1) || rc=$?
  printf '%-40s %4ds  %s\n' "${name%-*}" $((SECONDS - start)) "$(grep -E '^test result' "$log" | cut -d. -f1-2 || echo "rc=$rc")"
  if [ $rc -ne 0 ]; then echo "$name rc=$rc" >>"$2/failed"; tail -n 60 "$log"; fi
}
export -f run_one
# Das langsamste zuerst, sonst läuft es am Ende allein.
{ grep '/background-' "$out/list" || true; grep -v '/background-' "$out/list" || true; } |
  xargs -d '\n' -P "$jobs" -I{} bash -c 'run_one "$1" "$2"' _ {} "$out"
if [ -s "$out/failed" ]; then echo "schnelltest: ROT"; cat "$out/failed"; exit 1; fi
echo "schnelltest: alles grün, $(wc -l <"$out/list") Testprogramme"
