#!/bin/env bash
#
# Copyright (C) 2026 Zexshia
#
# This program is free software: you can redistribute it and/or modify
# it under the terms of the GNU General Public License as published by
# the Free Software Foundation, version 3.
#
# This program is distributed in the hope that it will be useful,
# but WITHOUT ANY WARRANTY; without even the implied warranty of
# MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
# GNU General Public License for more details.
#
# You should have received a copy of the GNU General Public License
# along with this program.  If not, see <https://www.gnu.org/licenses/>.
#

set -e

if [ -z "$GITHUB_WORKSPACE" ]; then
	echo "This script should only run on GitHub Actions!" >&2
	exit 1
fi

cd "$GITHUB_WORKSPACE" || {
	echo "Unable to cd to GITHUB_WORKSPACE" >&2
	exit 1
}

# Files whose sha256 sidecars verify.sh/customize.sh check for on-device.
need_integrity=(
	"mainfiles/AstralOpt"
	"mainfiles/service.sh"
	"mainfiles/action.sh"
	"mainfiles/uninstall.sh"
	"mainfiles/cleanup.sh"
	"mainfiles/module.prop"
	"mainfiles/tune.conf"
)

# Version info
#   - version: from the `version` file, e.g. "1.0"
#   - short_sha: 7-char commit hash of the build, e.g. "a1b2c3d"
#   - release_code: always "Release" (capitalized)
#   - version_code: total commit count on this ref -- monotonically
#     increasing, which is what Magisk needs to detect "is this an
#     update". A raw commit hash can't be used here since it's not
#     numeric and isn't guaranteed to sort correctly.
version="$(tr -d '\n\r ' < version)"
short_sha="$(git rev-parse --short=7 HEAD)"
version_code="$(git rev-list --count HEAD)"
release_code="$version_code-$short_sha-release"
file_version="$version-$release_code"
full_version="$version ($release_code)"

rm -rf mainfiles
mkdir -p mainfiles/META-INF/com/google/android

sed -e "s/version=.*/version=$full_version/" \
    -e "s/versionCode=.*/versionCode=$version_code/" \
    modules/module.prop > mainfiles/module.prop

# Binary (arm64-v8a only, matches customize.sh's abort_arch check)
BIN_PATH="Astral/target/aarch64-linux-android/release/AstralOpt"
if [ ! -f "$BIN_PATH" ]; then
	echo "ERROR: AstralOpt binary not found at $BIN_PATH" >&2
	exit 1
fi
cp "$BIN_PATH" mainfiles/AstralOpt

# Standard module files
cp modules/service.sh mainfiles/
cp modules/action.sh mainfiles/
cp modules/uninstall.sh mainfiles/
cp modules/verify.sh mainfiles/
cp modules/cleanup.sh mainfiles/
cp modules/customize.sh mainfiles/
cp modules/tune.conf mainfiles/
cp modules/META-INF/com/google/android/update-binary mainfiles/META-INF/com/google/android/update-binary
cp modules/META-INF/com/google/android/updater-script mainfiles/META-INF/com/google/android/updater-script
cp LICENSE mainfiles/ 2>/dev/null || true

if [ -f modules/banner.astral.jpg ]; then
	cp modules/banner.astral.jpg mainfiles/
	need_integrity+=("mainfiles/banner.astral.jpg")
else
	echo "::warning::modules/banner.astral.jpg not found - device install will fail on the banner check until it's added"
fi

chmod +x mainfiles/AstralOpt mainfiles/*.sh

# Generate sha256sum for integrity checkup
for file in "${need_integrity[@]}"; do
	bash .github/scripts/generatesha256.sh "$file"
done

# Parse version info for outputs
zipName="AstralOpt-$file_version.zip"
echo "zipName=$zipName" >>"$GITHUB_OUTPUT"
artifactName="${zipName%.zip}"
echo "artifactName=$artifactName" >>"$GITHUB_OUTPUT"
echo "zipPath=$GITHUB_WORKSPACE/$zipName" >>"$GITHUB_OUTPUT"

# Zip the file
cd ./mainfiles || {
	echo "Unable to cd to ./mainfiles" >&2
	exit 1
}

zip -r9 ../"$zipName" . -x '*placeholder*' '.shellcheckrc'
zip -z ../"$zipName" <<EOF
$file_version
Build Date $(date +"%a %b %d %H:%M:%S %Z %Y")
EOF