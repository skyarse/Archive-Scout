#!/usr/bin/env bash
set -euo pipefail
project=$(cd "$(dirname "$0")/.." && pwd)
output=$(realpath -m "${1:-$project/dist-appimage}")
binary=${ARCHIVE_SEARCH_BIN:-$project/target/release/archive-search}
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir -p "$output"
cd "$work"
fetch() {
    local repo=$1 asset=$2 name=$3 digest=$4
    if [[ -n "${GH_TOKEN:-}" ]]; then
        gh api -H 'Accept: application/octet-stream' "repos/$repo/releases/assets/$asset" > "$name"
    else
        curl --fail --silent --show-error --location --retry 3 \
            -H 'Accept: application/octet-stream' \
            "https://api.github.com/repos/$repo/releases/assets/$asset" -o "$name"
    fi
    echo "$digest  $name" | sha256sum --check
    chmod +x "$name"
}
# Pin the tagged release 1-alpha-20251107-1. Continuous builds replace their assets.
fetch linuxdeploy/linuxdeploy 313839329 linuxdeploy c20cd71e3a4e3b80c3483cef793cda3f4e990aca14014d23c544ca3ce1270b4d
fetch AppImage/appimagetool 715388534 appimagetool e8c1169c4af66c3184d7ee110713d4be04befe671fa358e2c1591ee840553b03
fetch AppImage/type2-runtime 657374641 runtime 617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46
unset GH_TOKEN
id=io.github.skyarse.ArchiveSearch
desktop="$work/$id.desktop"
cp "$project/packaging/$id.desktop" "$desktop"
printf 'X-AppImage-Version=%s\n' "${VERSION:?Set VERSION to the build version}" >> "$desktop"
rsvg-convert -w 256 -h 256 "$project/packaging/$id.svg" -o "$id.png"
export ARCH=x86_64 APPIMAGE_EXTRACT_AND_RUN=1
./linuxdeploy --appdir AppDir --executable "$binary" --desktop-file "$desktop" \
    --icon-file "$work/$id.png" --custom-apprun "$project/packaging/AppRun"
schema=AppDir/usr/share/glib-2.0/schemas
mkdir -p "$schema"
while IFS= read -r file; do
    case "$file" in /usr/share/glib-2.0/schemas/*.xml) cp "$file" "$schema/";; esac
done < <(dpkg -L gsettings-desktop-schemas libgtk-4-common)
glib-compile-schemas --strict "$schema"
install -Dm644 "$project/LICENSE" "AppDir/usr/share/licenses/archive-search/LICENSE"
name=Archive-Scout-x86_64.AppImage
update="gh-releases-zsync|skyarse|Archive-Scout|latest|$name.zsync"
cd "$output"
"$work/appimagetool" --runtime-file "$work/runtime" -u "$update" "$work/AppDir" "$name"
test "$(env -u APPIMAGE_EXTRACT_AND_RUN "./$name" --appimage-updateinformation)" = "$update"
grep -aFx "URL: $name" "$name.zsync"
sha256sum "$name" "$name.zsync" > SHA256SUMS
