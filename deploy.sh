#!/usr/bin/env bash
set -euo pipefail

if [[ "$#" -ne 1 || ! "$1" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]; then
    printf 'Use deploy.sh VERSION. For example, use deploy.sh 0.2.3.\n' >&2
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

# Gives the GitHub repository of this folder as OWNER/NAME, or nothing.
github_repository() {
    local url
    url="$(git -C "$script_dir" remote get-url origin 2>/dev/null)" || return 0
    if [[ "$url" =~ github\.com[:/]([^/]+/[^/]+)$ ]]; then
        printf '%s' "${BASH_REMATCH[1]%.git}"
    fi
}

# Gives the state of the Release run of the tag: none, running, success, failed or unknown.
release_state() {
    local repository="$1" answer
    answer="$(curl -fsS --max-time 15 -H 'Accept: application/vnd.github+json' \
        "https://api.github.com/repos/$repository/actions/runs?branch=v$version&event=push&per_page=1" \
        2>/dev/null)" || { printf 'unknown'; return 0; }
    if grep -Eq '"total_count": *0[^0-9]' <<<"$answer"; then
        printf 'none'
    elif grep -Eq '"conclusion": *"success"' <<<"$answer"; then
        printf 'success'
    elif grep -Eq '"conclusion": *"[a-z_]+"' <<<"$answer"; then
        printf 'failed'
    elif grep -Eq '"status": *"[a-z_]+"' <<<"$answer"; then
        printf 'running'
    else
        printf 'unknown'
    fi
}

# Pulls the image on the VPS. Waits while the Release workflow of GitHub makes the image.
wait_for_image() {
    local repository="" state error waited=0 told=0 complete=0
    local limit="${DEPLOY_WAIT_SECONDS:-1800}" pause=15
    # The run of GitHub tells nothing about an image in a different registry.
    if [[ -z "$GHCR_PREFIX" || "$GHCR_PREFIX" == ghcr.io/* ]] && command -v curl >/dev/null; then
        repository="$(github_repository)"
    fi
    while ! error="$(ssh -- "$VPS" "cd -- $remote_deploy_dir && docker compose --env-file .env.new pull --quiet" 2>&1)"; do
        state=unknown
        if [[ -n "$repository" ]]; then
            state="$(release_state "$repository")"
        fi
        case "$state" in
            none)
                # GitHub can show a new run some seconds after the push of the tag.
                if ((waited >= 60)); then
                    printf 'GitHub has no Release run for the tag v%s. Push the tag, then use this script again.\n' "$version" >&2
                    exit 1
                fi
                ;;
            failed)
                printf 'The Release run of GitHub for the tag v%s failed. No image exists.\n' "$version" >&2
                printf 'Read the run at https://github.com/%s/actions.\n' "$repository" >&2
                exit 1
                ;;
            success)
                # The run can end between the pull and this check, so one more pull follows.
                if ((complete == 0)); then
                    complete=1
                    continue
                fi
                printf 'The Release run of GitHub is complete, but the VPS cannot pull the image.\n%s\n' "$error" >&2
                exit 1
                ;;
        esac
        if ((waited >= limit)); then
            printf 'The VPS cannot pull the image after %s seconds.\n%s\n' "$waited" "$error" >&2
            exit 1
        fi
        if ((told == 0)); then
            printf 'The VPS cannot pull the image of version %s. The script tries again each %s seconds.\n' "$version" "$pause" >&2
            told=1
        fi
        if [[ "$state" == running ]]; then
            printf 'The Release run of GitHub is in progress. %s seconds.\n' "$waited" >&2
        fi
        sleep "$pause"
        waited=$((waited + pause))
    done
    printf 'The VPS has the image of version %s.\n' "$version"
}

# Gives the text of .env.
env_file() {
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
}

# A bad value stops the script here, before a change on the VPS.
env_text="$(env_file)"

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

# The last line proves that all the text arrived.
printf '%s\n# complete\n' "$env_text" | ssh -- "$VPS" "cd -- $remote_deploy_dir &&
    cat > .env.new && tail -n 1 .env.new | grep -qx '# complete'"

# The new file replaces .env only after the VPS has the image. An .env file with a version that
# has no image prevents a start of the runner.
wait_for_image
ssh -- "$VPS" "cd -- $remote_deploy_dir && mv -f .env.new .env"

# The image has no health check. The script examines the container two times, 20 seconds apart.
# It fails if the container does not run or if Docker started it again between the two times.
ssh -- "$VPS" "cd -- $remote_deploy_dir || exit 1
    container_state() {
        docker inspect --format '{{.State.Status}} {{.RestartCount}}' \"\$(docker compose ps --all --quiet covers)\"
    }
    result=1
    if docker compose up -d; then
        first=\$(container_state)
        sleep 20
        second=\$(container_state)
        case \"\$second\" in
            'running '*) if [ \"\$first\" = \"\$second\" ]; then result=0; fi ;;
        esac
    fi
    docker compose ps --all
    docker compose logs --tail 20 covers
    if [ \"\$result\" -ne 0 ]; then
        echo 'The runner did not start correctly. Read the log above.' >&2
    fi
    exit \"\$result\""
