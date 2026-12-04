#!/usr/bin/env bash
set -euo pipefail

REPO="X0RA/Slint_PutMPV"
BINARY_NAME="putmpv-linux-x86_64"
APP_BIN="putmpv"
APP_NAME="PutMPV"
FALLBACK_BINARY_URL="https://github.com/${REPO}/releases/latest/download/${BINARY_NAME}"
RELEASE_API_URL="https://api.github.com/repos/${REPO}/releases/latest"
ICON_URL="https://raw.githubusercontent.com/${REPO}/main/ui/assets/appicon.png"

# Default to /usr/local so a direct install never collides with distro packages
# (e.g. the AUR putmpv-bin package under /usr). Override with PREFIX=/some/path.
PREFIX="${PREFIX:-/usr/local}"
# Set PUTMPV_REQUIRE_CHECKSUM=1 to abort when no published SHA-256 can be found.
REQUIRE_CHECKSUM="${PUTMPV_REQUIRE_CHECKSUM:-0}"
BIN_DEST="${PREFIX}/bin/${APP_BIN}"
DESKTOP_DEST="${PREFIX}/share/applications/putmpv.desktop"
ICON_DEST="${PREFIX}/share/icons/hicolor/256x256/apps/putmpv.png"

if [ "$(uname -s)" != "Linux" ]; then
    echo "install-linux.sh: this installer only runs on Linux." >&2
    exit 1
fi

ARCH="$(uname -m)"
case "${ARCH}" in
    x86_64 | amd64)
        ;;
    *)
        echo "install-linux.sh: only Linux x86_64 builds are published." >&2
        echo "  detected arch: ${ARCH}" >&2
        exit 1
        ;;
esac

if ! command -v curl >/dev/null 2>&1; then
    echo "install-linux.sh: curl is required." >&2
    exit 1
fi

# Check the existing file or nearest existing ancestor directory for every target path.
needs_sudo=0
for target in "${BIN_DEST}" "${DESKTOP_DEST}" "${ICON_DEST}"; do
    probe="${target}"
    while [ ! -e "${probe}" ] && [ "${probe}" != "/" ]; do
        probe="$(dirname "${probe}")"
    done
    if [ ! -w "${probe}" ]; then
        needs_sudo=1
        break
    fi
done

if ! command -v sudo >/dev/null 2>&1 && [ "${needs_sudo}" -eq 1 ]; then
    echo "install-linux.sh: sudo is required to install to ${PREFIX}." >&2
    exit 1
fi

SUDO=()
if [ "${needs_sudo}" -eq 1 ]; then
    SUDO=(sudo)
    echo "${PREFIX} requires elevated permissions; sudo will be used."
fi

WORK_DIR="$(mktemp -d -t putmpv-install.XXXXXX)"
cleanup() {
    rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

# Run a command with sudo when required. Avoids "${SUDO[@]}" on an empty array,
# which bash < 4.4 reports as an unbound variable under `set -u`.
run_privileged() {
    if [ "${#SUDO[@]}" -gt 0 ]; then
        "${SUDO[@]}" "$@"
    else
        "$@"
    fi
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo "install-linux.sh: sha256sum or shasum is required to verify the download." >&2
        return 1
    fi
}

# Prints "<digest-or-empty>|<download-url-or-empty>|<checksum-asset-url-or-empty>"
# for the named asset in the GitHub release JSON on stdin.
parse_release_asset() {
    local asset="$1"
    if command -v python3 >/dev/null 2>&1; then
        python3 -c '
import json, sys
asset = sys.argv[1]
data = json.load(sys.stdin)
found_digest = found_url = sum_url = ""
for item in data.get("assets") or []:
    name = item.get("name") or ""
    url = item.get("browser_download_url") or ""
    if name == asset or url.rsplit("/", 1)[-1] == asset:
        found_digest = item.get("digest") or ""
        found_url = url
    elif name == asset + ".sha256" or url.rsplit("/", 1)[-1] == asset + ".sha256":
        sum_url = url
print(f"{found_digest}|{found_url}|{sum_url}")
' "${asset}" 2>/dev/null && return 0
    fi
    if command -v jq >/dev/null 2>&1; then
        jq -r --arg asset "${asset}" '
            (.assets // []) as $a
            | (($a[] | select(.name == $asset)) // {}) as $item
            | (($a[] | select(.name == ($asset + ".sha256"))) // {}) as $sum
            | "\($item.digest // "")|\($item.browser_download_url // "")|\($sum.browser_download_url // "")"
        ' 2>/dev/null && return 0
    fi
    tr -d '\r' | awk -v asset="${asset}" '
        function strval(line,   v) {
            v = line
            sub(/^[ \t]*"[^"]*"[ \t]*:[ \t]*/, "", v)
            sub(/[ \t]*,[ \t]*$/, "", v)
            sub(/^"/, "", v)
            sub(/"$/, "", v)
            return v
        }
        {
            gsub(/\{/, "\n{\n")
            gsub(/\}/, "\n}\n")
            gsub(/,[ \t]*"/, ",\n\"")
            nlines = split($0, lines, "\n")
            for (i = 1; i <= nlines; i++) {
                l = lines[i]
                sub(/^[ \t]+/, "", l)
                sub(/[ \t]+$/, "", l)
                if (l == "") continue
                if (l == "{") {
                    depth++
                    if (depth == 2) { cur_name = ""; cur_digest = ""; cur_url = "" }
                    continue
                }
                if (l == "}") {
                    if (depth == 2 && cur_url != "") {
                        b = cur_url; sub(/.*\//, "", b)
                        if (cur_name == asset || b == asset) { found_digest = cur_digest; found_url = cur_url }
                        if (cur_name == asset ".sha256" || b == asset ".sha256") { sum_url = cur_url }
                    }
                    if (depth > 0) depth--
                    continue
                }
                if (depth == 2) {
                    if (l ~ /^"name"[ \t]*:/) { cur_name = strval(l) }
                    else if (l ~ /^"digest"[ \t]*:/) { cur_digest = strval(l); if (cur_digest == "null") cur_digest = "" }
                    else if (l ~ /^"browser_download_url"[ \t]*:/) { cur_url = strval(l) }
                }
            }
        }
        END { printf "%s|%s|%s\n", found_digest, found_url, sum_url }
    '
}

BINARY_URL="${FALLBACK_BINARY_URL}"
EXPECTED_SHA256=""

echo "Fetching release metadata..."
if RELEASE_JSON="$(curl -fsSL -H 'Accept: application/vnd.github+json' "${RELEASE_API_URL}" 2>/dev/null)"; then
    IFS='|' read -r ASSET_DIGEST ASSET_URL SUM_URL <<<"$(printf '%s\n' "${RELEASE_JSON}" | parse_release_asset "${BINARY_NAME}")" || true
    if [ -n "${ASSET_URL:-}" ]; then
        # Download from the same release the digest came from.
        BINARY_URL="${ASSET_URL}"
    fi
    case "${ASSET_DIGEST:-}" in
        sha256:*) EXPECTED_SHA256="${ASSET_DIGEST#sha256:}" ;;
    esac
    if [ -z "${EXPECTED_SHA256}" ] && [ -n "${SUM_URL:-}" ]; then
        EXPECTED_SHA256="$(curl -fsSL "${SUM_URL}" 2>/dev/null | tr -d '\r' | awk 'NR==1{print $1}')" || EXPECTED_SHA256=""
    fi
else
    echo "Warning: could not fetch release metadata from the GitHub API." >&2
fi

EXPECTED_SHA256="$(printf '%s' "${EXPECTED_SHA256}" | tr '[:upper:]' '[:lower:]')"
if [ -n "${EXPECTED_SHA256}" ] && ! printf '%s' "${EXPECTED_SHA256}" | grep -Eq '^[0-9a-f]{64}$'; then
    echo "install-linux.sh: published checksum is malformed: ${EXPECTED_SHA256}" >&2
    exit 1
fi

if [ -z "${EXPECTED_SHA256}" ]; then
    if [ "${REQUIRE_CHECKSUM}" = "1" ]; then
        echo "install-linux.sh: no SHA-256 checksum published for ${BINARY_NAME}; aborting." >&2
        exit 1
    fi
    echo "Warning: no SHA-256 checksum found for ${BINARY_NAME}; integrity cannot be verified." >&2
fi

BINARY_PATH="${WORK_DIR}/${BINARY_NAME}"
ICON_PATH="${WORK_DIR}/putmpv.png"
DESKTOP_PATH="${WORK_DIR}/putmpv.desktop"

echo "Downloading ${BINARY_NAME}..."
curl -fL --progress-bar -o "${BINARY_PATH}" "${BINARY_URL}"

if [ -n "${EXPECTED_SHA256}" ]; then
    echo "Verifying SHA-256..."
    ACTUAL_SHA256="$(sha256_of "${BINARY_PATH}")"
    if [ "${ACTUAL_SHA256}" != "${EXPECTED_SHA256}" ]; then
        echo "install-linux.sh: SHA-256 mismatch for ${BINARY_NAME}; refusing to install." >&2
        echo "  expected: ${EXPECTED_SHA256}" >&2
        echo "  actual:   ${ACTUAL_SHA256}" >&2
        exit 1
    fi
    echo "Checksum OK."
fi
chmod +x "${BINARY_PATH}"

echo "Downloading application icon..."
curl -fL --progress-bar -o "${ICON_PATH}" "${ICON_URL}"

cat >"${DESKTOP_PATH}" <<EOF
[Desktop Entry]
Name=${APP_NAME}
Comment=Browse Put.io media and play with MPV
Exec=${APP_BIN}
Icon=putmpv
Type=Application
Categories=AudioVideo;Video;
Keywords=putio;mpv;media;video;
EOF

warn_if_libmpv_missing() {
    if command -v ldconfig >/dev/null 2>&1 && ldconfig -p 2>/dev/null | grep -q 'libmpv\.so'; then
        return
    fi

    if command -v pkg-config >/dev/null 2>&1 && pkg-config --exists mpv 2>/dev/null; then
        return
    fi

    echo "Warning: libmpv was not detected. PutMPV may not launch until it is installed." >&2
    echo "  Debian/Ubuntu: sudo apt install libmpv2" >&2
    echo "  Fedora: sudo dnf install mpv-libs" >&2
    echo "  Arch: sudo pacman -S mpv" >&2
}

warn_if_libmpv_missing

echo "Installing binary to ${BIN_DEST}..."
run_privileged install -Dm755 "${BINARY_PATH}" "${BIN_DEST}"

echo "Installing desktop launcher to ${DESKTOP_DEST}..."
run_privileged install -Dm644 "${DESKTOP_PATH}" "${DESKTOP_DEST}"

echo "Installing icon to ${ICON_DEST}..."
run_privileged install -Dm644 "${ICON_PATH}" "${ICON_DEST}"

if command -v update-desktop-database >/dev/null 2>&1; then
    run_privileged update-desktop-database "${PREFIX}/share/applications" >/dev/null 2>&1 || true
fi

if command -v gtk-update-icon-cache >/dev/null 2>&1; then
    run_privileged gtk-update-icon-cache -q -t -f "${PREFIX}/share/icons/hicolor" >/dev/null 2>&1 || true
fi

echo "Installed. Run with: ${APP_BIN}"
echo "Desktop launcher: ${APP_NAME}"
if [ "${PREFIX}" = "/usr/local" ] && [ -e "/usr/bin/${APP_BIN}" ]; then
    echo "Note: an older installation still exists at /usr/bin/${APP_BIN}. If it is not managed by a package manager, remove it so ${BIN_DEST} takes precedence." >&2
fi
