#!/usr/bin/env bash
# QA of install.sh (and, on Windows, install.ps1) against a release made here
# from a stand-in program: what a good download, a damaged one and an
# unsupported machine do. The real release files are tried in release.yml.
# On a system other than Linux, `uname` is a stand-in too.
set -uo pipefail
cd "$(dirname "$0")/../.."
WORK="$(mktemp -d)"
SERVER=
trap '[ -n "$SERVER" ] && kill "$SERVER" 2>/dev/null; rm -rf "$WORK"' EXIT
fails=0
check() { if [ "$1" = 0 ]; then echo "  ok   $2"; else echo "  FAIL $2"; fails=$((fails + 1)); fi; }

mkdir -p "$WORK/bin" "$WORK/release" "$WORK/pack"
printf '#!/bin/sh\ncase "$1" in -s) echo "${FAKE_OS:-Linux}" ;; *) echo "${FAKE_ARCH:-x86_64}" ;; esac\n' >"$WORK/bin/uname"
printf '#!/bin/sh\necho "freeway 9.9.9"\n' >"$WORK/pack/freeway"
chmod +x "$WORK/bin/uname" "$WORK/pack/freeway"
tar -czf "$WORK/release/freeway-x86_64-linux.tar.gz" -C "$WORK/pack" freeway
(cd "$WORK/release" && sha256sum freeway-x86_64-linux.tar.gz | sed 's/ \*/  /' >SHA256SUMS)
where="$WORK/release"; command -v cygpath >/dev/null && where="/$(cygpath -m "$where")"
export FREEWAY_RELEASE_URL="file://$where" FREEWAY_INSTALL_DIR="$WORK/to"
up() { local end=$((SECONDS + 10)); until curl -s -m 1 -o /dev/null "$1"; do [ $SECONDS -ge $end ] && return 1; sleep 0.1; done; }
run() { PATH="$WORK/bin:$PATH" sh install.sh >"$WORK/out" 2>&1; }

echo "INSTALL QA"
run; code=$?
[ $code = 0 ] && [ "$("$WORK/to/freeway" --version)" = "freeway 9.9.9" ]; check $? "a release is downloaded, checked and installed"
grep -q "is not in your PATH" "$WORK/out"; check $? "it says when the folder is not in PATH"
[ "$(ls -A "$WORK/to")" = "freeway" ]; check $? "and leaves nothing else there"
echo "the one before" >"$WORK/to/freeway"
printf 'x' >>"$WORK/release/freeway-x86_64-linux.tar.gz"
! run && grep -q "does not match its checksum" "$WORK/out" && grep -q "the one before" "$WORK/to/freeway"
check $? "a changed download is refused and the installed program stays"
FAKE_ARCH=aarch64; export FAKE_ARCH
! run && grep -q "could not download" "$WORK/out" && grep -q "the one before" "$WORK/to/freeway"; check $? "a missing file is an error, not an install"
FAKE_ARCH=riscv64; ! run && grep -q "no build for riscv64" "$WORK/out"; check $? "a machine without a build is told so"
unset FAKE_ARCH
FAKE_OS=FreeBSD; export FAKE_OS; ! run && grep -q "for Linux and macOS" "$WORK/out"; check $? "another system is told so"
# A Mac calls its processor arm64, and may have shasum but no sha256sum.
FAKE_OS=Darwin; FAKE_ARCH=arm64; export FAKE_ARCH
tar -czf "$WORK/release/freeway-aarch64-macos.tar.gz" -C "$WORK/pack" freeway
(cd "$WORK/release" && sha256sum freeway-aarch64-macos.tar.gz | sed 's/ \*/  /' >SHA256SUMS)
run && [ "$("$WORK/to/freeway" --version)" = "freeway 9.9.9" ]; check $? "a Mac gets the build for its processor"
sed 's/command -v sha256sum/false/' install.sh >"$WORK/noshasum.sh"
rm -rf "$WORK/to"; PATH="$WORK/bin:$PATH" sh "$WORK/noshasum.sh" >"$WORK/out" 2>&1 && [ -x "$WORK/to/freeway" ]; check $? "and one with only shasum too"
printf 'x' >>"$WORK/release/freeway-aarch64-macos.tar.gz"
! PATH="$WORK/bin:$PATH" sh "$WORK/noshasum.sh" >"$WORK/out" 2>&1 && grep -q "does not match its checksum" "$WORK/out"; check $? "where a changed download is refused as well"
unset FAKE_OS FAKE_ARCH
half="$WORK/half.sh"; head -c $(($(wc -c <install.sh) - 12)) install.sh >"$half"
rm -rf "$WORK/to"; PATH="$WORK/bin:$PATH" sh "$half" >/dev/null 2>&1; [ ! -e "$WORK/to" ]; check $? "half of the script does nothing"

if command -v powershell.exe >/dev/null && command -v node >/dev/null; then
  # A real program is needed here: a copy of one Windows has, under our name.
  FREEWAY="target/debug/freeway.exe"
  if [ -f "$FREEWAY" ]; then
    w="$(cygpath -m "$WORK")"
    cp "$FREEWAY" "$WORK/pack/freeway.exe"
    powershell.exe -NoProfile -Command "\$ProgressPreference='SilentlyContinue'; Compress-Archive -Path '$w/pack/freeway.exe' -DestinationPath '$w/release/freeway-x86_64-windows.zip'"
    (cd "$WORK/release" && sha256sum freeway-x86_64-windows.zip | sed 's/ \*/  /' >SHA256SUMS)
    printf 'const h=require("http"),f=require("fs"),p=require("path");h.createServer((q,r)=>{const b=p.join(process.argv[2],p.basename(q.url));q.url.length>1&&f.existsSync(b)?f.createReadStream(b).pipe(r):(r.statusCode=404,r.end())}).listen(18679,"127.0.0.1")' >"$WORK/serve.js"
    node "$w/serve.js" "$w/release" & SERVER=$!
    up http://127.0.0.1:18679/
    export FREEWAY_RELEASE_URL=http://127.0.0.1:18679 FREEWAY_INSTALL_DIR="$w/win"
    ps() { powershell.exe -NoProfile -ExecutionPolicy Bypass -File install.ps1 >"$WORK/out" 2>&1; }
    ps; [ $? = 0 ] && "$WORK/win/freeway.exe" --version | grep -q '^freeway '; check $? "Windows: a release is downloaded, checked and installed"
    # Over a running one: its data folder is in the scratch folder too.
    "$WORK/win/freeway.exe" server --data-dir "$w/data" --api-addr 127.0.0.1:18678 --proxy-addr 127.0.0.1:18680 --runtime process >/dev/null 2>&1 & running=$!
    up http://127.0.0.1:18678/health
    ps; [ $? = 0 ] && curl -s -m 2 -o /dev/null http://127.0.0.1:18678/health && "$WORK/win/freeway.exe" --version | grep -q '^freeway '; check $? "Windows: installing over a running server leaves it running"
    kill "$running" 2>/dev/null; wait "$running" 2>/dev/null; sleep 0.5
    ps; [ "$(ls -A "$WORK/win")" = "freeway.exe" ]; check $? "Windows: the next install removes the old one"
    echo x >>"$WORK/release/freeway-x86_64-windows.zip"; before="$(sha256sum <"$WORK/win/freeway.exe")"
    ps; [ $? != 0 ] && grep -q "checksum" "$WORK/out" && [ "$(sha256sum <"$WORK/win/freeway.exe")" = "$before" ]; check $? "Windows: a changed download is refused and the installed program stays"
  else
    echo "  skip install.ps1: no debug build"
  fi
fi

[ "$fails" = 0 ] && { echo "INSTALL QA: GREEN"; exit 0; }
echo "INSTALL QA: RED — $fails failed"; exit 1
