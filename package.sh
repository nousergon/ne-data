#!/bin/sh
# Builds what a release holds, into `candidate`: the program for Linux as a wheel, and a file that locks it and its
# installer by hash. Then it installs them the way a server does. Needs the `release-build` group of pyproject.toml.
set -eu
nousergon-release-channel ensure-version-anchor
version=$(python -m setuptools_scm)
# The version is written in a copy of the project, so nothing that is in git changes here, however this ends.
copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
git ls-files -z | xargs -0 cp --parents -t "$copy"
# Cargo writes 0.0.1.post2 as 0.0.1-post2.
sed -i "s/^version = \"0.0.0\"/version = \"$(echo "$version" | sed 's/\.post/-post/')\"/" "$copy/Cargo.toml"
(
    export CARGO_TARGET_DIR="$PWD/target"
    candidate=$PWD/candidate
    cd "$copy"
    cargo update --quiet --workspace
    maturin build --release --zig --compatibility manylinux_2_28 --target x86_64-unknown-linux-gnu --out "$candidate"
)
uv pip compile --quiet --group release --universal --python-version 3.12 --generate-hashes --no-header \
    -o candidate/host-deps.txt
made=$(nousergon-release-channel record candidate "$(git rev-parse HEAD)")

url=$(echo "$made" | jq -r .wheel_url)
wheel=$PWD/candidate/$(echo "$made" | jq -r .wheel)
host=$(mktemp -d)
sed "s|$url|file://$wheel|" candidate/ne-data-host.lock > "$host/lock"
uv venv --quiet --python 3.12 "$host/venv"
uv pip install --quiet --python "$host/venv" --no-deps --require-hashes -r "$host/lock"
"$host/venv/bin/ne-data" --version
