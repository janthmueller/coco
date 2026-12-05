#!/bin/sh
# Fixed, read-only transcript. Do not print or evaluate manager environment
# assignments: the manager may hold credentials unrelated to CoCo.
LC_ALL=C
export LC_ALL
printf 'coco-worker/2\n'
platform=$(uname -s) || exit 1
printf '%s\n' "$platform"
# Same worker-side override as the launcher. Treat the value as one
# executable, never as shell syntax or additional arguments.
codex_binary=${COCO_CODEX_BINARY-codex}
"$codex_binary" --version || printf 'codex unavailable\n'
git --version || printf 'git unavailable\n'

if [ "$platform" != Linux ]; then
    printf 'launcher skipped\n'
    exit 0
fi

if ! manager_env=$(systemctl --user --no-pager show-environment 2>/dev/null); then
    printf 'manager unavailable\n'
    exit 0
fi

manager_path=
seen_path=
while IFS= read -r assignment; do
    case "$assignment" in
        PATH=*)
            if [ -n "$seen_path" ]; then
                printf 'launcher path unverified\n'
                exit 0
            fi
            seen_path=yes
            manager_path=${assignment#PATH=}
            ;;
    esac
done <<EOF
$manager_env
EOF
unset manager_env assignment

# systemctl emits shell-escaped assignments. Only accept literal, absolute
# search paths here: don't run a shell with a reconstructed environment or
# guess the launcher's working directory for empty/relative entries.
case "$manager_path" in
    ''|*[!a-zA-Z0-9_./:+-]*|:*|*:|*::*)
        printf 'launcher path unverified\n'
        exit 0
        ;;
esac
saved_ifs=$IFS
IFS=:
# Unquoted expansion deliberately splits the already validated literal list.
set -- $manager_path
IFS=$saved_ifs
for directory in "$@"; do
    case "$directory" in
        /*) ;;
        *)
            printf 'launcher path unverified\n'
            exit 0
            ;;
    esac
done
for directory in "$@"; do
    if [ -f "$directory/git" ] && [ -x "$directory/git" ]; then
        printf 'launcher git available\n'
        exit 0
    fi
done
printf 'launcher git missing\n'
