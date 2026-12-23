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
#
# Codeberg refuses some networks outright (Daytona's egress IPs get HTTP 429), so a package whose
# Codeberg repository has a GitHub copy is fetched from that copy when Codeberg fails. A git
# package is pinned by commit id, and the copy is accepted only after `zig fetch` hashes it to the
# pinned hash. GitHub refuses git some of the time a commit that no branch holds any more
# (sergot/zigimg, 2026-12-23) but serves its archive, which is accepted on the same terms.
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

# <Codeberg repository> <GitHub copy holding the same commits>, one per line.
# Vexu/arocc is aro's home before it moved to ziglang/arocc on Codeberg.
mirrors='https://codeberg.org/ziglang/arocc https://github.com/Vexu/arocc'

# Prints another address for the package: the archive of a GitHub commit, or the GitHub copy of a
# Codeberg repository. Fails without one.
mirror_of() {
  local url=$1 from to repo
  case "$url" in
    git+https://github.com/*#*)
      repo=${url#git+https://github.com/}; repo=${repo%%#*}; repo=${repo%%\?*}
      printf 'https://codeload.github.com/%s/tar.gz/%s\n' "${repo%.git}" "${url##*#}"
      return 0 ;;
  esac
  while read -r from to; do
    case "$url" in
      *"$from" | *"$from"[#?/.]*) printf '%s%s%s\n' "${url%%"$from"*}" "$to" "${url#*"$from"}"; return 0 ;;
    esac
  done <<<"$mirrors"
  return 1
}

# Downloads one package into the empty directory $x. Every step returns on failure: callers run
# it as a condition, where set -e does not apply.
fetch() {
  local url=$1 x=$2 dl="$tmp/dl"
  case "$url" in
    git+*)
      local repo=${url#git+} commit
      commit=${repo##*#}; repo=${repo%%#*}; repo=${repo%%\?*}
      git -C "$x" init -q &&
        git -C "$x" fetch -q --depth 1 "$repo" "$commit" &&
        git -C "$x" checkout -q FETCH_HEAD &&
        rm -rf "$x/.git"
      ;;
    *)
      curl -fsSL --retry 3 --retry-all-errors -o "$dl" "$url" &&
        tar -xf "$dl" -C "$x"
      ;;
  esac
}

# A mirror's tree in $1 is only trusted when zig itself hashes it to the pinned hash.
verify() {
  local dir=$1 url=$2 hash=$3 got
  command -v zig >/dev/null 2>&1 || { echo "zig-prefetch: no zig to verify $url" >&2; return 1; }
  got=$(zig fetch --cache-dir "$tmp/zig-cache" --pkg-dir "$tmp/zig-pkg" "$dir") ||
    { echo "zig-prefetch: zig cannot hash $url" >&2; return 1; }
  [ "$got" = "$hash" ] ||
    { echo "zig-prefetch: $url hashes to $got, build.zig.zon pins $hash" >&2; return 1; }
}

unpack() {
  local url=$1 hash=$2 x="$tmp/x" mirror='' src
  rm -rf "$tmp/dl" "$x"; mkdir -p "$x"
  if ! fetch "$url" "$x"; then
    mirror=$(mirror_of "$url") || { echo "zig-prefetch: cannot fetch $url" >&2; return 1; }
    echo "zig-prefetch: $url failed; fetching $mirror"
    rm -rf "$tmp/dl" "$x"; mkdir -p "$x"
    fetch "$mirror" "$x" || { echo "zig-prefetch: cannot fetch $mirror" >&2; return 1; }
  fi
  # Zig strips a single top-level directory, as its own fetch does.
  src=$x
  if [ "$(ls -A "$x" | wc -l | tr -d ' ')" = 1 ] && [ -d "$x/$(ls -A "$x")" ]; then src="$x/$(ls -A "$x")"; fi
  [ -z "$mirror" ] || verify "$src" "$mirror" "$hash" || return 1
  mv "$src" "$pkg/$hash"
}

fetched=0
while :; do
  # The project's own manifests, its path packages (pkg/*) and each fetched package's root
  # manifest; examples and tests inside them pin placeholder URLs nothing builds. nullglob: before
  # the first package lands zig-pkg is empty, and an unmatched pattern must not reach pinned().
  shopt -s nullglob
  zons=("$root"/build.zig.zon "$root"/pkg/*/build.zig.zon "$pkg"/*/build.zig.zon)
  shopt -u nullglob
  todo=$(pinned "${zons[@]}" | while read -r url hash; do [ -d "$pkg/$hash" ] || echo "$url $hash"; done | sort -u)
  [ -n "$todo" ] || break
  while read -r url hash; do
    echo "zig-prefetch: $hash <- $url"
    unpack "$url" "$hash"
    fetched=$((fetched + 1))
  done <<<"$todo"
done
echo "zig-prefetch: $fetched fetched, $(ls -A "$pkg" | wc -l | tr -d ' ') packages in $pkg"
