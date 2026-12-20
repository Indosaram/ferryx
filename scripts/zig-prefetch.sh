#!/usr/bin/env bash
# Fill <zig project>/zig-pkg/<hash> with every URL dependency the project's build.zig.zon files
# pin, downloaded with curl, so `zig build` never fetches anything itself.
#
#   scripts/zig-prefetch.sh [<zig project root>]   (default src-tauri/vendor/ghostty)
#
# The XenoBox runner's egress proxy answers zig's own package fetch with HTTP 501 while curl gets
# through, so the ghostty build fails there unless its packages are already in place. Zig 0.17
# keeps fetched packages project-local in <root>/zig-pkg/<hash> and uses a directory that exists
# under the pinned hash as is. Those manifests and the root manifest of each unpacked package are
# read (lazy dependencies included: all of ghostty's come to well under 100 MB), so the set is
# fixed by the submodule revision and the result can be cached on it.
set -euo pipefail

root=${1:-src-tauri/vendor/ghostty}
[ -f "$root/build.zig.zon" ] || { echo "zig-prefetch: no build.zig.zon in $root" >&2; exit 2; }
pkg="$root/zig-pkg"
mkdir -p "$pkg"
tmp=$(mktemp -d "${TMPDIR:-/tmp}/zig-prefetch.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

# Prints "<url> <hash>" for each dependency of the given build.zig.zon files that has both.
pinned() {
  grep -hoE '\.(url|hash) = "[^"]+"' "$@" 2>/dev/null | awk -F'"' '
    /^\.url/ { url = $2; next }
    /^\.hash/ { if (url != "") print url, $2; url = "" }'
}

unpack() {
  local url=$1 hash=$2 dl="$tmp/dl" x="$tmp/x" src
  rm -rf "$dl" "$x"; mkdir -p "$x"
  case "$url" in
    git+*)
      local repo=${url#git+} commit
      commit=${repo##*#}; repo=${repo%%#*}; repo=${repo%%\?*}
      git -C "$x" init -q
      git -C "$x" fetch -q --depth 1 "$repo" "$commit"
      git -C "$x" checkout -q FETCH_HEAD
      rm -rf "$x/.git"
      ;;
    *)
      curl -fsSL --retry 3 --retry-all-errors -o "$dl" "$url"
      tar -xf "$dl" -C "$x"
      ;;
  esac
  # Zig strips a single top-level directory, as its own fetch does.
  src=$x
  if [ "$(ls -A "$x" | wc -l | tr -d ' ')" = 1 ] && [ -d "$x/$(ls -A "$x")" ]; then src="$x/$(ls -A "$x")"; fi
  mv "$src" "$pkg/$hash"
}

fetched=0
while :; do
  # The project's own manifests, its path packages (pkg/*) and each fetched package's root
  # manifest; examples and tests inside them pin placeholder URLs nothing builds.
  zons=$(ls "$root"/build.zig.zon "$root"/pkg/*/build.zig.zon "$pkg"/*/build.zig.zon 2>/dev/null)
  # shellcheck disable=SC2086 # one path per line, none with spaces
  todo=$(pinned $zons | while read -r url hash; do [ -d "$pkg/$hash" ] || echo "$url $hash"; done | sort -u)
  [ -n "$todo" ] || break
  while read -r url hash; do
    echo "zig-prefetch: $hash <- $url"
    unpack "$url" "$hash"
    fetched=$((fetched + 1))
  done <<<"$todo"
done
echo "zig-prefetch: $fetched fetched, $(ls -A "$pkg" | wc -l | tr -d ' ') packages in $pkg"
