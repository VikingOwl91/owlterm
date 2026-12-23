#!/usr/bin/env bash
set -euo pipefail

BIN="${1:-target/release/owlterm}"
OUT_DIR="${2:-target/macos}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"

if [ ! -x "${BIN}" ]; then
    echo "error: binary not executable: ${BIN}" >&2
    exit 1
fi

VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "${ROOT_DIR}/Cargo.toml" | head -n 1)"
if [ -z "${VERSION}" ]; then
    echo "error: could not read version from Cargo.toml" >&2
    exit 1
fi

APP="${OUT_DIR}/Owlterm.app"
rm -rf "${APP}"
mkdir -p "${APP}/Contents/MacOS" "${APP}/Contents/Resources"

sed "s/@VERSION@/${VERSION}/g" "${ROOT_DIR}/packaging/macos/Info.plist.in" > "${APP}/Contents/Info.plist"
cp "${BIN}" "${APP}/Contents/MacOS/owlterm"
chmod 0755 "${APP}/Contents/MacOS/owlterm"
# What `owlterm deploy` copies to servers; it looks next to owlterm.
HEADLESS="$(dirname "${BIN}")/owlterm-headless"
if [ -x "${HEADLESS}" ]; then
    cp "${HEADLESS}" "${APP}/Contents/MacOS/owlterm-headless"
    chmod 0755 "${APP}/Contents/MacOS/owlterm-headless"
fi

if command -v plutil >/dev/null 2>&1; then
    plutil -lint "${APP}/Contents/Info.plist"
fi

if command -v codesign >/dev/null 2>&1; then
    if [ -e "${APP}/Contents/MacOS/owlterm-headless" ]; then
        codesign --force --sign - "${APP}/Contents/MacOS/owlterm-headless"
    fi
    codesign --force --deep --sign - "${APP}"
    codesign --verify --deep --strict "${APP}"
fi

echo "${APP}"
