#!/usr/bin/bash
set -euo pipefail

repo_dir="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo_dir"

cargo test --locked --manifest-path covers/Cargo.toml
cargo clippy --locked --manifest-path covers/Cargo.toml -- -D warnings
cargo build --release --locked --target x86_64-unknown-linux-musl --manifest-path covers/Cargo.toml

deploy_dir="$(mktemp -d)"
trap 'rm -rf "$deploy_dir"' EXIT
cp covers/target/x86_64-unknown-linux-musl/release/musicindex-covers "$deploy_dir/"
cp covers/Dockerfile covers/compose.yaml "$deploy_dir/"

host="user@vps.example.org"
if ! ssh "$host" test -d /srv/http/musicindex/art; then
    echo >&2 "Cannot access /srv/http/musicindex/art on the VPS. Make sure SSH works. Make sure the folder exists."
    exit 1
fi

rsync -av "$deploy_dir/" "$host:musicindex-covers/"
echo "Use pushsite.sh before the first start. It installs the nginx locations and the service list."
ssh "$host" 'cd musicindex-covers && docker compose up -d --build && docker compose ps && docker compose logs --tail 20 covers'

echo "Service list at https://musicindex.org/.well-known/musicindex.json"
