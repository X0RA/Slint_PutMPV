#!/usr/bin/env bash
set -euo pipefail

REPO="X0RA/Slint_PutMPV"
DMG_NAME="putmpv-macos-arm64.dmg"
APP_NAME="PutMPV.app"
APP_PARENT="/Applications"
APP_DEST="${APP_PARENT}/${APP_NAME}"
FALLBACK_DMG_URL="https://github.com/${REPO}/releases/latest/download/${DMG_NAME}"
RELEASE_API_URL="https://api.github.com/repos/${REPO}/releases/latest"
# Set PUTMPV_REQUIRE_CHECKSUM=1 to abort when no published SHA-256 can be found.
REQUIRE_CHECKSUM="${PUTMPV_REQUIRE_CHECKSUM:-0}"

if [ "$(uname -s)" != "Darwin" ]; then
    echo "install-macos.sh: this installer only runs on macOS." >&2
    exit 1
fi

if [ "$(uname -m)" != "arm64" ]; then
    echo "install-macos.sh: only Apple Silicon (arm64) builds are published." >&2
    echo "  detected arch: $(uname -m)" >&2
    exit 1
fi

WORK_DIR="$(mktemp -d -t putmpv-install.XXXXXX)"
MOUNT_POINT=""
STAGE_PATH="${APP_PARENT}/.${APP_NAME}.new.$$"
BACKUP_PATH="${APP_PARENT}/.${APP_NAME}.prev.$$"
SUDO=""

cleanup() {
    # If we moved the old bundle aside but the new one never landed, put it back.
    if [ -e "${BACKUP_PATH}" ] && [ ! -e "${APP_DEST}" ]; then
        echo "Restoring previous ${APP_DEST}..." >&2
        ${SUDO} mv "${BACKUP_PATH}" "${APP_DEST}" 2>/dev/null || \
            echo "install-macos.sh: could not restore backup; it remains at ${BACKUP_PATH}" >&2
    fi
    if [ -e "${STAGE_PATH}" ]; then
        ${SUDO} rm -rf "${STAGE_PATH}" 2>/dev/null || true
    fi
    if [ -n "${MOUNT_POINT}" ] && [ -d "${MOUNT_POINT}" ]; then
        hdiutil detach "${MOUNT_POINT}" -quiet >/dev/null 2>&1 || true
    fi
    rm -rf "${WORK_DIR}"
}
trap cleanup EXIT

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

DMG_URL="${FALLBACK_DMG_URL}"
EXPECTED_SHA256=""

echo "Fetching release metadata..."
if RELEASE_JSON="$(curl -fsSL -H 'Accept: application/vnd.github+json' "${RELEASE_API_URL}" 2>/dev/null)"; then
    IFS='|' read -r ASSET_DIGEST ASSET_URL SUM_URL <<<"$(printf '%s\n' "${RELEASE_JSON}" | parse_release_asset "${DMG_NAME}")" || true
    if [ -n "${ASSET_URL:-}" ]; then
        # Download from the same release the digest came from.
        DMG_URL="${ASSET_URL}"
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
    echo "install-macos.sh: published checksum is malformed: ${EXPECTED_SHA256}" >&2
    exit 1
fi

if [ -z "${EXPECTED_SHA256}" ]; then
    if [ "${REQUIRE_CHECKSUM}" = "1" ]; then
        echo "install-macos.sh: no SHA-256 checksum published for ${DMG_NAME}; aborting." >&2
        exit 1
    fi
    echo "Warning: no SHA-256 checksum found for ${DMG_NAME}; integrity cannot be verified." >&2
fi

DMG_PATH="${WORK_DIR}/${DMG_NAME}"
echo "Downloading ${DMG_NAME}..."
curl -fL --progress-bar -o "${DMG_PATH}" "${DMG_URL}"

if [ -n "${EXPECTED_SHA256}" ]; then
    echo "Verifying SHA-256..."
    ACTUAL_SHA256="$(shasum -a 256 "${DMG_PATH}" | awk '{print $1}')"
    if [ "${ACTUAL_SHA256}" != "${EXPECTED_SHA256}" ]; then
        echo "install-macos.sh: SHA-256 mismatch for ${DMG_NAME}; refusing to install." >&2
        echo "  expected: ${EXPECTED_SHA256}" >&2
        echo "  actual:   ${ACTUAL_SHA256}" >&2
        exit 1
    fi
    echo "Checksum OK."
fi

echo "Mounting DMG..."
MOUNT_POINT="$(hdiutil attach "${DMG_PATH}" -nobrowse -readonly | awk -F '\t' '/\/Volumes\//{print $NF; exit}')"

if [ -z "${MOUNT_POINT}" ] || [ ! -d "${MOUNT_POINT}/${APP_NAME}" ]; then
    echo "install-macos.sh: failed to locate ${APP_NAME} inside the DMG." >&2
    exit 1
fi

if [ ! -w "${APP_PARENT}" ] || { [ -e "${APP_DEST}" ] && [ ! -w "${APP_DEST}" ]; }; then
    SUDO="sudo"
    echo "${APP_PARENT} is not writable; sudo will be used."
fi

# 1. Stage the new bundle on the destination volume so the final move is an atomic rename.
echo "Staging ${APP_NAME}..."
${SUDO} rm -rf "${STAGE_PATH}"
${SUDO} ditto "${MOUNT_POINT}/${APP_NAME}" "${STAGE_PATH}"
${SUDO} xattr -dr com.apple.quarantine "${STAGE_PATH}" 2>/dev/null || true

# 2. Move any existing bundle aside.
if [ -e "${APP_DEST}" ]; then
    ${SUDO} mv "${APP_DEST}" "${BACKUP_PATH}"
fi

# 3. Move the staged bundle into place, restoring the backup on failure.
echo "Installing to ${APP_DEST}..."
if ! ${SUDO} mv "${STAGE_PATH}" "${APP_DEST}"; then
    echo "install-macos.sh: failed to move new bundle into place." >&2
    if [ -e "${BACKUP_PATH}" ]; then
        ${SUDO} mv "${BACKUP_PATH}" "${APP_DEST}" && echo "Restored previous ${APP_DEST}." >&2
    fi
    exit 1
fi

# 4. Only now drop the previous bundle.
if [ -e "${BACKUP_PATH}" ]; then
    ${SUDO} rm -rf "${BACKUP_PATH}" || \
        echo "Warning: could not remove old bundle at ${BACKUP_PATH}" >&2
fi

echo "Installed. Open with: open \"${APP_DEST}\""
