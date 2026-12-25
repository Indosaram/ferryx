# shellcheck shell=sh
# The shell form of scripts/lib/test-env.mjs, over the same list.
# Usage: . scripts/lib/test-env.sh; eval "$(fx_scrub_script scripts/lib/test-inputs.txt)"
# fx_scrub_script prints POSIX sh that unsets every inherited FERRYX_* variable that is not a
# documented test input, so that it can also be sent to another host.
fx_scrub_script() {
  _fx_inputs=$(grep -v '^[[:space:]]*\(#\|$\)' "$1" | tr '\n' '|') || return 1
  printf 'for _fx_v in $(env | sed -n %s); do case $_fx_v in %s) ;; *) unset "$_fx_v" ;; esac; done\n' \
    "'s/^\\(FERRYX_[A-Za-z0-9_]*\\)=.*/\\1/p'" "${_fx_inputs%|}"
}
