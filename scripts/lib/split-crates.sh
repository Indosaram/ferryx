# Reads crates/split-crates.txt (one manifest path per line, relative to repo root;
# blank lines and # comments allowed). If missing, returns 0 with no output.
# If any listed manifest does not exist, prints its path to stderr and returns 1.

fx_split_crates_list() {
  local repo_root="${1:-.}"
  local list_file="$repo_root/crates/split-crates.txt"
  [ -f "$list_file" ] || return 0
  local raw line trimmed
  local -a entries=()
  while IFS= read -r raw || [ -n "$raw" ]; do
    line=${raw%$'\r'}
    line=${line%%#*}
    trimmed=$(printf '%s' "$line" | sed -e 's/^[[:space:]]*//' -e 's/[[:space:]]*$//')
    [ -n "$trimmed" ] || continue
    if [ ! -f "$repo_root/$trimmed" ]; then
      echo "split-crates: listed manifest does not exist: $trimmed" >&2
      return 1
    fi
    entries+=("$trimmed")
  done < "$list_file"
  if [ "${#entries[@]}" -gt 0 ]; then
    printf '%s\n' "${entries[@]}"
  fi
  return 0
}
