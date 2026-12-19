#!/bin/sh
# Installs the Ferryx sccache setup for the current user (Linux x86_64/aarch64, macOS).
# Expects sccache-wrap and s3.toml next to this script. If s3.env is present next to this
# script or at ~/.config/sccache/s3.env, sccache-wrap uses S3 when reachable and falls back
# automatically to local disk cache ($HOME/.cache/sccache, 30G) when S3 is down or absent.
# Writes rustc-wrapper into $CARGO_HOME/config.toml (default ~/.cargo), backing it up once.
set -eu
SRC=$(cd "$(dirname "$0")" && pwd)
V=0.21.0
D="$HOME/.local/share/sccache/$V"
case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) T=x86_64-unknown-linux-musl;; Linux-aarch64) T=aarch64-unknown-linux-musl;;
  Darwin-arm64) T=aarch64-apple-darwin;; Darwin-x86_64) T=x86_64-apple-darwin;;
  *) echo "unsupported $(uname -sm)" >&2; exit 1;;
esac
if [ ! -x "$D/sccache" ]; then
  mkdir -p "$D"
  curl -fsSL "https://github.com/mozilla/sccache/releases/download/v$V/sccache-v$V-$T.tar.gz" \
    | tar -xz -C "$D" --strip-components=1 "sccache-v$V-$T/sccache"
fi
mkdir -p "$HOME/.config/sccache" "$HOME/.local/bin" "${CARGO_HOME:-$HOME/.cargo}"
if [ -f "$SRC/s3.env" ]; then install -m 600 "$SRC/s3.env" "$HOME/.config/sccache/s3.env"; fi
install -m 644 "$SRC/s3.toml" "$HOME/.config/sccache/s3.toml"
install -m 755 "$SRC/sccache-wrap" "$HOME/.local/bin/sccache-wrap"
C="${CARGO_HOME:-$HOME/.cargo}/config.toml"; W="$HOME/.local/bin/sccache-wrap"
[ -f "$C" ] && [ ! -f "$C.bak-20261209" ] && cp "$C" "$C.bak-20261209"
if [ -f "$C" ] && grep -q '^rustc-wrapper' "$C"; then
  sed -i.tmp "s#^rustc-wrapper *=.*#rustc-wrapper = \"$W\"#" "$C" && rm -f "$C.tmp"
elif [ -f "$C" ] && grep -q '^\[build\]' "$C"; then
  awk -v w="$W" '{print} /^\[build\]/{print "rustc-wrapper = \"" w "\""}' "$C" > "$C.tmp" && mv "$C.tmp" "$C"
else
  printf '\n[build]\nrustc-wrapper = "%s"\n' "$W" >> "$C"
fi
"$W" --start-server >/dev/null 2>&1 || true
"$W" --show-stats | grep -E "Cache location|Version" || true
grep -n rustc-wrapper "$C"
# Probe: a fixed crate in two git checkouts; the second must hit.
P=$(mktemp -d)
for d in a b; do
  mkdir -p "$P/$d/src"; git -C "$P/$d" init -q 2>/dev/null || mkdir -p "$P/$d/.git"
  printf '[package]\nname="fxsccprobe"\nversion="0.1.0"\nedition="2021"\n' > "$P/$d/Cargo.toml"
  echo 'pub fn f()->u32{20261209}' > "$P/$d/src/lib.rs"
  (cd "$P/$d" && PATH="${CARGO_HOME:-$HOME/.cargo}/bin:$HOME/.cargo/bin:$PATH" CARGO_INCREMENTAL=0 CARGO_TARGET_DIR="$P/$d/target" cargo build -q)
done
"$W" --show-stats | grep -E "^Cache (hits|misses) \(Rust\)|Cache errors|Cache write errors" | tr -s ' ' | tr '\n' ';'; echo
rm -rf "$P"
echo INSTALL_OK
