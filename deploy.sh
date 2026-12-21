#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -ne 1 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'Use deploy.sh VERSION. For example, use deploy.sh 0.1.0.\n' >&2
    exit 1
fi
version="$1"
script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"

# The script uses environment values before values from deploy.env.
env_vps="${VPS:-}"
env_vps_dir="${VPS_DIR:-}"
env_art_dir="${COVERS_ART_DIR:-}"
env_ghcr_prefix="${GHCR_PREFIX:-}"
env_index="${COVERS_INDEX:-}"
env_contact_url="${COVERS_CONTACT_URL:-}"
if [[ -f "$script_dir/deploy.env" ]]; then
    # shellcheck source=/dev/null
    source "$script_dir/deploy.env"
fi
VPS="${env_vps:-${VPS:-}}"
VPS_DIR="${env_vps_dir:-${VPS_DIR:-}}"
COVERS_ART_DIR="${env_art_dir:-${COVERS_ART_DIR:-}}"
GHCR_PREFIX="${env_ghcr_prefix:-${GHCR_PREFIX:-}}"
COVERS_INDEX="${env_index:-${COVERS_INDEX:-}}"
COVERS_CONTACT_URL="${env_contact_url:-${COVERS_CONTACT_URL:-}}"

for name in VPS VPS_DIR COVERS_ART_DIR; do
    if [[ -z "${!name}" ]]; then
        printf 'Set %s in the environment or in deploy.env.\n' "$name" >&2
        exit 1
    fi
done

quote_remote_path() {
    printf "'%s'" "${1//\'/\'\\\'\'}"
}

# Compose reads a value in single quotes literally, so a value cannot contain a quote or a line break.
write_setting() {
    if [[ "$2" == *"'"* || "$2" == *$'\n'* ]]; then
        printf 'The value of %s contains a quote or a line break. Remove it.\n' "$1" >&2
        exit 1
    fi
    printf "%s='%s'\n" "$1" "$2"
}

remote_art_dir="$(quote_remote_path "$COVERS_ART_DIR")"
remote_deploy_dir="$(quote_remote_path "$VPS_DIR")"
if ! ssh -- "$VPS" "test -d $remote_art_dir"; then
    printf 'Cannot access the art folder on the VPS. Make sure the SSH connection works.\n' >&2
    printf 'If the folder is missing, use this command on the VPS.\n' >&2
    printf '  install -d -o 10001 -g 10001 %s\n' "$remote_art_dir" >&2
    exit 1
fi

ssh -- "$VPS" "mkdir -p -- $remote_deploy_dir"
rsync -av --secluded-args -- "$script_dir/compose.yaml" "$VPS:$VPS_DIR/"

{
    write_setting COVERS_VERSION "$version"
    write_setting COVERS_ART_DIR "$COVERS_ART_DIR"
    if [[ -n "$GHCR_PREFIX" ]]; then
        write_setting COVERS_IMAGE "$GHCR_PREFIX/musicindex-covers"
    fi
    if [[ -n "$COVERS_INDEX" ]]; then
        write_setting COVERS_INDEX "$COVERS_INDEX"
    fi
    if [[ -n "$COVERS_CONTACT_URL" ]]; then
        write_setting COVERS_CONTACT_URL "$COVERS_CONTACT_URL"
    fi
} | ssh -- "$VPS" "cd -- $remote_deploy_dir && cat > .env"

ssh -- "$VPS" "cd -- $remote_deploy_dir &&
    docker compose pull &&
    docker compose up -d &&
    docker compose ps &&
    docker compose logs --tail 20 covers"
