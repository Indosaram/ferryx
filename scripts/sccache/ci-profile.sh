#!/bin/sh
# Turns ci-profile.toml on for this checkout: .cargo/config.toml includes the copy when it exists.
here=$(dirname "$0")
cp "$here/ci-profile.toml" "$here/../../.cargo/ci-profile.toml"
