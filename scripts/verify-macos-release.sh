#!/usr/bin/env bash
run_sidecar() {
 if [[ "$sidecar_mode" == rosetta ]]; then arch -x86_64 "$@"; else "$@"; fi
}

verify_sidecars() {
 local candidate="$1" version="$2" expected="$3" skill_dir="$4" host sidecar_mode binary guide reported
 host="$(uname -m)"
 sidecar_mode=native
 if [[ "$host" != "$expected" ]]; then
  if [[ "$host" == arm64 && "$expected" == x86_64 ]] && arch -x86_64 /usr/bin/true >/dev/null 2>&1; then
   sidecar_mode=rosetta
  else
   echo "Cannot verify embedded Skill for $expected on $host. Use a matching host or install Rosetta on arm64 for x86_64." >&2
   if [[ "${REQUIRE_SIGNED:-0}" == 1 ]]; then return 1; fi
   return 0
  fi
 fi
 for binary in "$candidate/Contents/Resources/bin/codex-core" "$candidate/Contents/Resources/bin/cublet-cleaner"; do
  if ! reported="$(run_sidecar "$binary" --mcp-version)" || [[ "$reported" != "$version" ]]; then
   echo "MCP version does not match Cublet: $binary" >&2; return 1
  fi
  guide="$(run_sidecar "$binary" --skill)" || return 1
  [[ "${guide%%$'\n'*}" == "[cublet:skill] version $version" && "${guide##*$'\n'}" == '[cublet:skill] end of guide' ]] || { echo "Invalid embedded Skill guide markers: $binary" >&2; return 1; }
  if ! reported="$(run_sidecar "$binary" --skill-path)" || [[ "$reported" != "$skill_dir" ]]; then
   echo "Packaged Skill path does not match Cublet: $binary" >&2; return 1
  fi
 done
}

# Source the functions to exercise architecture handling in isolation.
if [[ "${BASH_SOURCE[0]}" != "$0" ]]; then return; fi
set -euo pipefail
[[ "$(uname -s)" == Darwin ]] || { echo 'macOS is required' >&2; exit 1; }
app_path="${1:?usage: verify-macos-release.sh APP [DMG] [arm64|x64]}"
dmg_path="${2:-}"
arch="${3:-arm64}"
case "$arch" in arm64) expected=arm64;; x64) expected=x86_64;; *) echo 'Unknown architecture' >&2; exit 1;; esac
script_dir="$(cd "$(dirname "$0")" && pwd -P)"
verify_app() {
 local candidate="$1" executable bundle_id signature binary version minimum skill_dir
 version="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$candidate/Contents/Info.plist")"
 minimum="$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$candidate/Contents/Info.plist")"
 [[ "$minimum" == 13.0 ]] || { echo "Unexpected minimum macOS: $minimum" >&2; exit 1; }
 [[ -z "${EXPECTED_VERSION:-}" || "$version" == "$EXPECTED_VERSION" ]] || { echo "Unexpected version: $version" >&2; exit 1; }
 executable="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$candidate/Contents/Info.plist")"
 bundle_id="$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$candidate/Contents/Info.plist")"
 [[ "$bundle_id" == com.zeeland.codex-storage-manager.electron ]] || { echo 'Unexpected bundle identity' >&2; exit 1; }
 skill_dir="$candidate/Contents/Resources/skills/cublet"
 [[ -f "$skill_dir/SKILL.md" && ! -L "$skill_dir/SKILL.md" ]] || { echo "Missing regular Skill guide: $skill_dir/SKILL.md" >&2; exit 1; }
 node "$script_dir/skill-package.mjs" "$candidate/Contents/Resources"
 skill_dir="$(cd "$skill_dir" && pwd -P)"
 for binary in "$candidate/Contents/MacOS/$executable" "$candidate/Contents/Resources/bin/codex-core" "$candidate/Contents/Resources/bin/cublet-cleaner"; do
  [[ -x "$binary" && "$(lipo -archs "$binary")" == "$expected" ]] || { echo "Wrong architecture: $binary" >&2; exit 1; }
  if [[ "${REQUIRE_SIGNED:-0}" == 1 ]]; then
   codesign --verify --strict "$binary"
   signature="$(codesign -dv --verbose=4 "$binary" 2>&1)"
   [[ "$signature" == *"TeamIdentifier=QRP7F2GTGJ"* && "$signature" == *"Authority=Developer ID Application: Foundria, LLC"* ]] || { echo 'Unexpected signing identity' >&2; exit 1; }
  fi
 done
 verify_sidecars "$candidate" "$version" "$expected" "$skill_dir"
 if [[ "${REQUIRE_SIGNED:-0}" == 1 ]]; then
  codesign --verify --deep --strict "$candidate"
  spctl --assess --type execute --verbose=2 "$candidate"
 fi
 if [[ "${REQUIRE_NOTARIZATION:-0}" == 1 ]]; then xcrun stapler validate "$candidate"; fi
}
verify_app "$app_path"
if [[ -n "$dmg_path" ]]; then
 hdiutil verify "$dmg_path"
 if [[ "${REQUIRE_SIGNED:-0}" == 1 ]]; then codesign --verify --strict "$dmg_path"; fi
 if [[ "${REQUIRE_NOTARIZATION:-0}" == 1 ]]; then
  xcrun stapler validate "$dmg_path"
  spctl --assess --type open --context context:primary-signature --verbose=2 "$dmg_path"
 fi
 mount_point="$(mktemp -d "${TMPDIR:-/tmp}/cublet-dmg.XXXXXX")"
 trap 'hdiutil detach "$mount_point" >/dev/null 2>&1 || true; rmdir "$mount_point" 2>/dev/null || true' EXIT
 hdiutil attach -nobrowse -readonly -mountpoint "$mount_point" "$dmg_path" >/dev/null
 verify_app "$mount_point/Cublet.app"
fi
echo "Cublet $arch bundle verification passed"
