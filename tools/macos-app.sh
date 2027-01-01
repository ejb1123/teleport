#!/usr/bin/env bash
# Turn the macOS `nix build` result into a self-contained, signed and
# notarised Teleport.app (docs/distribution.md, "macOS application").
#
#   tools/macos-app.sh [options]
#
#   --result PATH        nix build output (default: ./result, built if missing)
#   --out DIR            where to write Teleport.app and archives (default: dist)
#   --identity NAME      codesign identity, e.g. "Developer ID Application: Jane
#                        Doe (TEAMID1234)"; default "-" (ad-hoc: runs on this
#                        Mac only, cannot be notarised)
#   --keychain PATH      keychain holding the identity (CI)
#   --notary-profile P   notarise with a `xcrun notarytool store-credentials`
#                        profile, or set the environment instead:
#                          NOTARY_KEY (path to an App Store Connect API .p8),
#                          NOTARY_KEY_ID, NOTARY_ISSUER; or
#                          NOTARY_APPLE_ID, NOTARY_TEAM_ID, NOTARY_PASSWORD
#                          (an app-specific password)
#   --dmg                also build, sign (and notarise) Teleport-VERSION-ARCH.dmg
#   --skip-notarize      sign but do not notarise even if credentials are set
#
# What it does:
#   1. copies the unwrapped Rust binary, GStreamer's plugin scanner, the
#      plugins, libfido2 and every /nix/store dylib they load into the bundle
#      (Contents/MacOS, PlugIns, Frameworks), rewriting install
#      names to @rpath so nothing refers to /nix/store any more. Two store
#      libraries with one file name each get a copy (the later one renamed
#      NAME-HASH.REST); libraries opened by a compiled-in /nix/store path
#      are bundled and the path pointed at @rpath. Then it checks every
#      bundled Mach-O: no /nix/store load command, rpath or library path,
#      and every symbol imported from a bundled library exported by it;
#   2. writes Info.plist (bundle id dev.teleport.Teleport, version, playback
#      and microphone usage strings), Teleport.icns and the UI font;
#   3. signs every Mach-O inside-out with the hardened runtime
#      (`codesign --options runtime --timestamp`) and the entitlements in
#      packaging/macos/Teleport.entitlements, then the bundle;
#   4. with credentials: `notarytool submit --wait`, `stapler staple`,
#      `spctl --assess` and a zip of the stapled app.
#
# The bundled binary finds its plugins, font and libfido2 from its own
# location (app_bundle_environment in src/main.rs), not a wrapper script.
# Needs the Xcode command line tools (codesign, install_name_tool, otool, dyld_info,
# notarytool, stapler, iconutil, sips, PlistBuddy, ditto, hdiutil).
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
result=$root/result
out=$root/dist
identity=-
keychain=
notary_profile=
make_dmg=0
skip_notarize=0

die() {
    echo "macos-app: $*" >&2
    exit 1
}

while [ $# -gt 0 ]; do
    case "$1" in
    --result) result=$2; shift 2 ;;
    --out) out=$2; shift 2 ;;
    --identity) identity=$2; shift 2 ;;
    --keychain) keychain=$2; shift 2 ;;
    --notary-profile) notary_profile=$2; shift 2 ;;
    --dmg) make_dmg=1; shift ;;
    --skip-notarize) skip_notarize=1; shift ;;
    -h | --help) sed -n '2,/^set -euo/p' "$0" | sed '$d; s/^# \{0,1\}//'; exit 0 ;;
    *) die "unknown option $1 (see --help)" ;;
    esac
done

[ "$(uname -s)" = Darwin ] || die "runs on macOS only"
for tool in codesign install_name_tool otool dyld_info iconutil sips ditto xcrun /usr/libexec/PlistBuddy; do
    command -v "$tool" >/dev/null || die "$tool not found (install the Xcode command line tools)"
done

if [ ! -e "$result" ]; then
    echo "Building the Nix package..."
    nix build "$root" -o "$result"
fi
wrapper=$result/bin/teleport
binary=$result/bin/.teleport-wrapped
[ -x "$binary" ] || die "$binary not found; is $result a macOS build of this flake?"
# ScreenCaptureKit must remain optional on systems predating macOS 13.
# Check the actual linker output before distributing the executable.
otool -l "$binary" | awk '
    $1 == "cmd" { weak = ($2 == "LC_LOAD_WEAK_DYLIB") }
    $1 == "name" && /ScreenCaptureKit\.framework\// && weak { found = 1 }
    END { exit !found }
' || die "ScreenCaptureKit is missing or was not weak-linked"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -n 1)
arch=$(lipo -archs "$binary" 2>/dev/null || uname -m)
[ -n "$version" ] || die "no version in Cargo.toml"

# Paths the Nix wrapper script sets: plugins, font and libfido2.
store_paths() {
    grep -o "/nix/store/[^'\":\$ ]*$1" "$wrapper" | sort -u
}
plugin_dirs=$(store_paths '/lib/gstreamer-1.0')
font=$(store_paths 'DejaVuSans.ttf' | head -n 1)
libfido2=$(store_paths '/libfido2[.0-9]*dylib' | head -n 1)
[ -n "$plugin_dirs" ] || die "no GStreamer plugin directories in $wrapper"
[ -f "$font" ] || die "no UI font in $wrapper"
[ -f "$libfido2" ] || die "no libfido2 in $wrapper"
# GStreamer's plugin scanner lives next to the library the binary loads.
gst_lib=$(otool -L "$binary" | awk '/libgstreamer-1\.0\..*dylib/ { print $1; exit }')
[ -n "$gst_lib" ] || die "the binary does not link libgstreamer"
scanner=$(dirname "$(dirname "$gst_lib")")/libexec/gstreamer-1.0/gst-plugin-scanner
[ -x "$scanner" ] || die "gst-plugin-scanner not found at $scanner"

app=$out/Teleport.app
contents=$app/Contents
rm -rf "$app"
mkdir -p "$contents/MacOS" "$contents/Frameworks" "$contents/PlugIns" \
    "$contents/Resources/fonts"
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
# Which store file each bundled library came from: "REALPATH<TAB>BUNDLED".
# (No associative arrays: macOS ships bash 3.2.)
bundled=$work/bundled
: >"$bundled"

# Bundled Mach-O files, for rewriting and signing.
machos=()

# install -m 755, writable so install_name_tool can edit the copy.
copy() {
    cp -L "$1" "$2"
    chmod 755 "$2"
    machos+=("$2")
}

# The file a store path finally points to: two install names (libfoo.1.dylib,
# libfoo.dylib) may be links to one library, which is bundled once.
realpath_of() {
    perl -MCwd=abs_path -e 'print abs_path($ARGV[0]) // die "$ARGV[0]: $!\n"' "$1"
}

# The bundled copy of a store library ($1, a real path), if there is one yet.
bundled_copy() {
    awk -F '\t' -v src="$1" '$1 == src { print $2; exit }' "$bundled"
}

# The store library a bundled copy ($1) came from.
bundled_source() {
    awk -F '\t' -v dest="$1" '$2 == dest { print $1; exit }' "$bundled"
}

# /nix/store dylibs a Mach-O file loads (system libraries are left alone).
# A dylib's own install name, which otool -L also lists, is not one of them.
nix_deps() {
    local id
    id=$(otool -D "$1" | tail -n +2)
    otool -L "$1" | tail -n +2 | awk '{ print $1 }' | grep '^/nix/store/' \
        | grep -vxF "${id:-/}" || true
}

# Absolute /nix/store library paths compiled into a Mach-O file as strings:
# what it dlopens by path (nixpkgs points GStreamer's soup plugins at its
# libsoup and libffi at its trampolines this way), which otool -L cannot see.
# Paths in load commands (install names, dependencies, rpaths) are left to
# install_name_tool.
nix_dlopens() {
    perl -0777 -ne 'print "$1\n" while m{\0(/nix/store/[0-9a-z]{32}-[^/\0]+/(?:[^\0]*/)?[^/\0]+\.(?:dylib|so)(?:\.[0-9]+)*)\0}g' "$1" |
        sort -u | grep -vxF -f <(otool -l "$1" | awk '$1 == "name" || $1 == "path" { print $2 }'; echo /) || true
}

# Library names that may be bundled twice, from two different store paths.
# nixpkgs' Darwin libiconv and GNU libiconv are both libiconv.2.dylib, with
# different symbols, and different dependents need each. Any other name
# seen twice is fatal: two copies of GLib, GStreamer or FFmpeg in one
# process each keep their own type registry and globals, so the app would
# break at run time (a GObject type registered twice, a plugin loaded
# against the other copy) rather than at build time.
# libmpg123.0.dylib: nixpkgs builds mpg123 twice (the same 1.33.7, with
# different options) for FFmpeg and for GStreamer's mpg123 plugin. It is a
# self-contained decoder with no shared registry or global state, so each
# dependent keeping its own copy is safe (checked at run time: no plugin
# load failures).
duplicate_allowed() {
    case "$1" in
    libiconv.2.dylib | libmpg123.0.dylib) return 0 ;;
    *) return 1 ;;
    esac
}

# Copies a store library into Frameworks under the name it is referred to by,
# then its dependencies, recursively. Two different libraries with an
# allowed duplicate name (duplicate_allowed) each get their own copy: the
# later one is bundled as NAME-HASH.REST (libiconv-np8ldxal.2.dylib), and
# each dependent is pointed at the copy of the library it was linked
# against when install names are rewritten below.
bundle_lib() {
    local dep=$1 src name dest stem
    [ -f "$dep" ] || die "missing dependency $dep"
    src=$(realpath_of "$dep")
    [ -z "$(bundled_copy "$src")" ] || return 0
    name=$(basename "$dep")
    dest=$contents/Frameworks/$name
    if [ -e "$dest" ] || [ -L "$dest" ]; then
        case "$src" in
        /nix/store/*) ;;
        *) die "$dep ($src) is named like the bundled $name but is not in /nix/store" ;;
        esac
        duplicate_allowed "$name" ||
            die "two different libraries named $name: $(bundled_source "$contents/Frameworks/$name")" \
                "and $src (a second copy of one library must not ship; if both are really" \
                "needed, add $name to duplicate_allowed with the reason)"
        stem=${name%%.*}
        dest=$contents/Frameworks/$stem-$(echo "${src#/nix/store/}" | cut -c 1-8)${name#"$stem"}
        if [ -e "$dest" ] || [ -L "$dest" ]; then
            die "cannot bundle $src: both $name and $(basename "$dest") are taken"
        fi
        echo "macos-app: two libraries named $name: $(bundled_source "$contents/Frameworks/$name")" \
            "and $src, bundled as $(basename "$dest")" >&2
    fi
    copy "$dep" "$dest"
    printf '%s\t%s\n' "$src" "$dest" >>"$bundled"
    bundle_deps "$dep"
}

bundle_deps() {
    local dep
    while IFS= read -r dep; do
        [ -n "$dep" ] || continue
        bundle_lib "$dep"
    done < <(nix_deps "$1")
}

copy "$binary" "$contents/MacOS/teleport"
bundle_deps "$binary"
# sdl2-compat dlopens SDL3 from a constructor (@loader_path/libSDL3.dylib,
# then its rpath), which otool -L cannot see. Without it, it shows a modal
# alert and aborts, and a headless run waits on the alert for ever.
sdl2=$(otool -L "$binary" | awk '/libSDL2/ { print $1; exit }')
if [ -n "$sdl2" ]; then
    sdl3=
    while IFS= read -r dir; do
        if [ -e "$dir/libSDL3.dylib" ]; then
            sdl3=$dir/libSDL3.dylib
            break
        fi
    done < <(otool -l "$sdl2" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }')
    [ -n "$sdl3" ] || die "no libSDL3.dylib on the rpath of $sdl2"
    bundle_lib "$sdl3"
    [ "$(bundled_copy "$(realpath_of "$sdl3")")" = "$contents/Frameworks/libSDL3.dylib" ] ||
        die "$sdl3 must be bundled as libSDL3.dylib, which another library has"
fi
copy "$scanner" "$contents/MacOS/gst-plugin-scanner"
bundle_deps "$scanner"
for dir in $plugin_dirs; do
    for plugin in "$dir"/*.dylib "$dir"/*.so; do
        [ -e "$plugin" ] || continue
        name=$(basename "$plugin")
        if [ -e "$contents/PlugIns/$name" ]; then
            # Two different plugins would register under one name and only
            # one could load, so a second copy must be the same file.
            cmp -s "$plugin" "$contents/PlugIns/$name" ||
                die "two different GStreamer plugins named $name (one is $plugin)"
            continue
        fi
        copy "$plugin" "$contents/PlugIns/$name"
        bundle_deps "$plugin"
    done
done
# System playback feeds the Opus encoder through appsrc. These are dynamic
# plugins, so the Mach-O dependency walk cannot detect a missing one.
for plugin in app audioconvert opus; do
    [ -e "$contents/PlugIns/libgst$plugin.dylib" ] || [ -e "$contents/PlugIns/libgst$plugin.so" ] ||
        die "missing GStreamer plugin for desktop audio: $plugin"
done
# libfido2 is opened by path (TELEPORT_LIBFIDO2), so it keeps a fixed name.
bundle_lib "$libfido2"
fido_name=$(basename "$(bundled_copy "$(realpath_of "$libfido2")")")
[ "$fido_name" = libfido2.dylib ] || ln -sf "$fido_name" "$contents/Frameworks/libfido2.dylib"

# Libraries opened by a /nix/store path compiled in as a string: bundle them
# (the list grows as they are added, and they may open more) and point the
# string at the copy. The string keeps its length and its tail, which the
# linker may share with shorter strings: /nix/store/HASH-pkg/lib/libX.dylib
# becomes @rpath////...////libX.dylib, which dlopen finds through the rpath
# of the calling image (every bundled image has Frameworks on it).
dlopen_patches=$work/dlopens
: >"$dlopen_patches"
i=0
while [ "$i" -lt "${#machos[@]}" ]; do
    file=${machos[$i]}
    i=$((i + 1))
    while IFS= read -r target; do
        [ -n "$target" ] || continue
        [ -f "$target" ] || die "$file opens $target by path, which does not exist"
        bundle_lib "$target"
        printf '%s\t%s\t%s\n' "$file" "$target" \
            "$(basename "$(bundled_copy "$(realpath_of "$target")")")" >>"$dlopen_patches"
    done < <(nix_dlopens "$file")
done
while IFS=$'\t' read -r file target name; do
    echo "macos-app: $(basename "$file") opens $target: pointing it at @rpath/$name" >&2
    TARGET=$target NAME=$name perl -0777 -pi -e '
        my ($old, $name) = ($ENV{TARGET}, $ENV{NAME});
        my $pad = length($old) - length("\@rpath/") - length($name);
        die "no room for $name in $old\n" if $pad < 1;
        my $new = "\@rpath" . ("/" x $pad) . "/" . $name;
        s/\0\Q$old\E\0/\0$new\0/g or die "$old not found\n";
    ' "$file"
done <"$dlopen_patches"

# Rewrite every /nix/store reference to @rpath (the copy of the library it
# was linked against) and drop Nix's rpaths.
for file in "${machos[@]}"; do
    args=()
    while IFS= read -r dep; do
        [ -n "$dep" ] || continue
        copy_of=$(bundled_copy "$(realpath_of "$dep")")
        [ -n "$copy_of" ] || die "$file loads $dep, which was not bundled"
        args+=(-change "$dep" "@rpath/$(basename "$copy_of")")
    done < <(nix_deps "$file")
    # A dylib lists its own install name first in otool -L; plugins have
    # one too, and it must not stay a /nix/store path. (Bundles have none.)
    if [ -n "$(otool -D "$file" | tail -n +2)" ]; then
        args+=(-id "@rpath/$(basename "$file")")
    fi
    case "$file" in
    */Frameworks/*) rpath=@loader_path ;;
    */PlugIns/*) rpath=@loader_path/../Frameworks ;;
    *) rpath=@executable_path/../Frameworks ;;
    esac
    while IFS= read -r old; do
        args+=(-delete_rpath "$old")
    done < <(otool -l "$file" | awk '/cmd LC_RPATH/ { getline; getline; print $2 }' | sort -u)
    args+=(-add_rpath "$rpath")
    install_name_tool "${args[@]}" "$file"
done

# Check the result statically, on every Mach-O file in the bundle:
#  - no load command, install name or rpath names /nix/store, and no string
#    is a /nix/store library path (something would dlopen it);
#  - every bundled library a file loads exists in Frameworks;
#  - every symbol a file imports from a bundled library is exported by that
#    copy (or a library it re-exports), so dyld cannot fail with "Symbol not
#    found" as it did when two libiconv.2.dylib were collapsed into one.
# Imports name their library by its short name (libiconv for
# libiconv.2.dylib, libgstreamer-1.0 for libgstreamer-1.0.0.dylib): it is
# matched to the file's bundled dependency whose name is SHORT.dylib or
# starts with SHORT. .
exports_of() {
    local lib=$1 cache sub
    cache=$work/exports/$(basename "$lib")
    if [ ! -f "$cache" ]; then
        mkdir -p "$work/exports"
        # Defined external symbols from the symbol table (nm), plus symbols
        # re-exported by name ("[re-export] _sym (from libother)", dyld_info).
        # Not dyld_info for the defined ones: it cannot parse some x86_64
        # dylibs ("chained fixups, seg_count exceeds number of segments", as
        # with nixpkgs' x86_64 libswresample) and then lists nothing, which
        # read as "exports nothing". On arm64 both give the same list.
        nm -gU "$lib" | awk 'NF == 3 { print $3 }' >"$cache.tmp"
        dyld_info -exports "$lib" | awk '$1 == "[re-export]" { print $2 }' >>"$cache.tmp"
        while IFS= read -r sub; do
            case "$sub" in
            @rpath/*) exports_of "$contents/Frameworks/${sub#@rpath/}" >>"$cache.tmp" ;;
            esac
        done < <(otool -l "$lib" | awk '$2 == "LC_REEXPORT_DYLIB" { getline; getline; print $2 }')
        LC_ALL=C sort -u "$cache.tmp" >"$cache"
    fi
    cat "$cache"
}
problems=$work/problems
: >"$problems"
while IFS= read -r file; do
    rel=${file#"$contents"/}
    otool -l "$file" | awk -v f="$rel" '($1 == "name" || $1 == "path") && $2 ~ /^\/nix\/store\// {
        print f ": load command or rpath " $2 }' >>"$problems"
    nix_dlopens "$file" | sed "s|^|$rel: opens |" >>"$problems"
    deps=()
    while IFS= read -r dep; do
        case "$dep" in
        @rpath/*)
            if [ -f "$contents/Frameworks/${dep#@rpath/}" ]; then
                deps+=("${dep#@rpath/}")
            else
                echo "$rel: loads $dep, which is not in Frameworks" >>"$problems"
            fi
            ;;
        @*) echo "$rel: loads $dep (only @rpath/ is expected)" >>"$problems" ;;
        esac
    done < <(otool -l "$file" | awk '$1 == "cmd" { load = ($2 ~ /^LC_(LOAD|LOAD_WEAK|REEXPORT|LAZY_LOAD|LOAD_UPWARD)_DYLIB$/) }
        load && $1 == "name" { print $2 }')
    [ "${#deps[@]}" -gt 0 ] || continue
    # "SHORT SYMBOL" for each non-weak import.
    # From the symbol table (nm -m: "(undefined) external _sym (from lib)"),
    # not dyld_info: dyld_info cannot parse some x86_64 dylibs at all, and
    # prints chained-fixup imports without the "0x" column, which an earlier
    # version of this check skipped (58 files' imports were never checked).
    nm -mu "$file" >"$work/imports.raw" ||
        die "$rel: nm could not read its imports"
    awk '/\(from / && !/ weak / { from = $NF; sub(/\)$/, "", from); print from, $3 }' \
        "$work/imports.raw" >"$work/imports"
    while IFS= read -r short; do
        match=
        for dep in "${deps[@]}"; do
            case "$dep" in
            "$short.dylib" | "$short".*)
                [ -z "$match" ] || die "$rel: cannot tell whether imports from $short come from $match or $dep"
                match=$dep
                ;;
            esac
        done
        [ -n "$match" ] || continue # a system library
        awk -v s="$short" '$1 == s { print $2 }' "$work/imports" | LC_ALL=C sort -u |
            LC_ALL=C comm -23 - <(exports_of "$contents/Frameworks/$match") |
            sed "s|^|$rel: imports from $match, which does not export |" >>"$problems"
    done < <(awk '{ print $1 }' "$work/imports" | sort -u)
done < <(find "$contents" -type f -exec sh -c 'file -b "$1" | grep -q "^Mach-O" && echo "$1"' sh {} \;)
if [ -s "$problems" ]; then
    head -n 40 "$problems" >&2
    die "$(wc -l <"$problems" | tr -d ' ') problems in the bundle (above); it would not run without /nix/store"
fi

# Resources: font, icon, Info.plist.
cp -L "$font" "$contents/Resources/fonts/DejaVuSans.ttf"
iconset=$(mktemp -d)/Teleport.iconset
mkdir -p "$iconset"
for size in 16 32 128 256 512; do
    sips -z "$size" "$size" "$root/packaging/icons/dev.teleport.Teleport.png" \
        --out "$iconset/icon_${size}x${size}.png" >/dev/null
    double=$((size * 2))
    sips -z "$double" "$double" "$root/packaging/icons/dev.teleport.Teleport.png" \
        --out "$iconset/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$iconset" -o "$contents/Resources/Teleport.icns"
rm -rf "$(dirname "$iconset")"

plist=$contents/Info.plist
cp "$root/packaging/Info.plist" "$plist"
chmod 644 "$plist"
build=$(cd "$root" && git rev-list --count HEAD 2>/dev/null || echo 1)
/usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $version" "$plist"
/usr/libexec/PlistBuddy -c "Set :CFBundleVersion $build" "$plist"
minos=$(otool -l "$binary" | awk '/cmd LC_BUILD_VERSION/ { f = 1 } f && $1 == "minos" { print $2; exit }')
if [ -n "$minos" ]; then
    /usr/libexec/PlistBuddy -c "Add :LSMinimumSystemVersion string $minos" "$plist"
fi
plutil -lint "$plist" >/dev/null

# Sign inside-out: libraries and plugins, helpers, then the main executable
# with its entitlements, then the bundle. --timestamp needs a real identity.
# Ad-hoc signatures carry no Team ID, which the hardened runtime's library
# validation would reject, so they go without it.
if [ "$identity" = - ]; then
    sign=(codesign --force --sign -)
else
    sign=(codesign --force --options runtime --sign "$identity" --timestamp)
fi
if [ -n "$keychain" ]; then
    sign+=(--keychain "$keychain")
fi
entitlements=$root/packaging/macos/Teleport.entitlements
for file in "${machos[@]}"; do
    case "$file" in
    "$contents"/MacOS/*) ;;
    *) "${sign[@]}" "$file" ;;
    esac
done
# The plugin scanner runs plugin code too (ORC), so it gets the same set.
"${sign[@]}" --entitlements "$entitlements" "$contents/MacOS/gst-plugin-scanner"
"${sign[@]}" --entitlements "$entitlements" "$contents/MacOS/teleport"
"${sign[@]}" --entitlements "$entitlements" "$app"
codesign --verify --strict --deep --verbose=2 "$app"
# A library that cannot load can block on a modal alert, so bound the run
# (macOS has no timeout(1)).
perl -e 'alarm 120; exec @ARGV or die "exec: $!"' "$contents/MacOS/teleport" --version ||
    die "the bundled teleport --version failed or hung"

zip=$out/Teleport-$version-$arch.zip
notarize() {
    if [ -n "$notary_profile" ]; then
        xcrun notarytool submit "$1" --keychain-profile "$notary_profile" --wait
    elif [ -n "${NOTARY_KEY-}" ]; then
        xcrun notarytool submit "$1" --key "$NOTARY_KEY" --key-id "${NOTARY_KEY_ID:?}" \
            --issuer "${NOTARY_ISSUER:?}" --wait
    else
        xcrun notarytool submit "$1" --apple-id "${NOTARY_APPLE_ID:?}" \
            --team-id "${NOTARY_TEAM_ID:?}" --password "${NOTARY_PASSWORD:?}" --wait
    fi
}
can_notarize=0
if [ "$skip_notarize" = 0 ] && [ "$identity" != - ] &&
    { [ -n "$notary_profile" ] || [ -n "${NOTARY_KEY-}" ] || [ -n "${NOTARY_APPLE_ID-}" ]; }; then
    can_notarize=1
fi
if [ "$can_notarize" = 1 ]; then
    # notarytool takes a zip; the ticket is stapled to the app itself.
    ditto -c -k --keepParent "$app" "$zip"
    notarize "$zip"
    xcrun stapler staple "$app"
    xcrun stapler validate "$app"
    spctl --assess --type execute --verbose=2 "$app"
else
    echo "Not notarised (needs a Developer ID identity and notary credentials)." >&2
fi
rm -f "$zip"
ditto -c -k --keepParent "$app" "$zip"

create_dmg() (
    staging=$(mktemp -d)
    trap 'rm -rf "$staging"' EXIT
    cp -R "$app" "$staging/"
    ln -s /Applications "$staging/Applications"
    # Hosted runners can briefly hold the image open. Retry only EBUSY.
    for delay in 2 4 8 0; do
        rm -f "$dmg"
        if message=$(LC_ALL=C hdiutil create -volname Teleport -srcfolder "$staging" \
            -fs HFS+ -format UDZO "$dmg" 2>&1); then
            exit 0
        else
            status=$?
        fi
        printf '%s\n' "$message" >&2
        if [[ $delay == 0 || $message != *"Resource busy"* ]]; then
            rm -f "$dmg"
            exit "$status"
        fi
        echo "Retrying DMG creation in $delay seconds" >&2
        sleep "$delay"
    done
)

if [ "$make_dmg" = 1 ]; then
    dmg=$out/Teleport-$version-$arch.dmg
    create_dmg
    if [ "$identity" != - ]; then
        sign_dmg=(codesign --force --sign "$identity" --timestamp)
        if [ -n "$keychain" ]; then
            sign_dmg+=(--keychain "$keychain")
        fi
        "${sign_dmg[@]}" "$dmg"
    fi
    if [ "$can_notarize" = 1 ]; then
        notarize "$dmg"
        xcrun stapler staple "$dmg"
    fi
    echo "$dmg"
fi
echo "$app"
echo "$zip"
