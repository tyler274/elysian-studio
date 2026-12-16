#!/usr/bin/env bash
# Push GitHub's main, all tags, and LFS objects to the mirrors in mirrors.txt.
# Usage: scripts/mirror-push.sh [--dry-run] [name...]
#   MIRROR_SSH_COMMAND  optional; exported as GIT_SSH_COMMAND (used by CI).
set -euo pipefail

here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
list="$here/mirrors.txt"
dry=0
want=()
for arg in "$@"; do
  case $arg in
    --dry-run) dry=1 ;;
    -h|--help) sed -n '2,4s/^# \{0,1\}//p' "$0"; exit 0 ;;
    -*) echo "unknown flag: $arg" >&2; exit 2 ;;
    *) want+=("$arg") ;;
  esac
done

[[ -n ${MIRROR_SSH_COMMAND:-} ]] && export GIT_SSH_COMMAND=$MIRROR_SSH_COMMAND

run() {
  echo "+ $*"
  (( dry )) || "$@"
}

cd "$here/.."
ref=refs/remotes/origin/main
run git fetch --tags origin "+refs/heads/main:$ref"
run git lfs fetch --all origin "$ref"
sha=$(git rev-parse --verify "$ref^{commit}")
echo "main = $sha"

names=() status=()
while read -r name url _; do
  [[ -z $name || $name == \#* ]] && continue
  if (( ${#want[@]} )) && [[ " ${want[*]} " != *" $name "* ]]; then continue; fi
  echo "== $name ($url)"
  if run git lfs push --all "$url" "$ref" &&
     run git push --force "$url" "$sha:refs/heads/main" &&
     run git push --force --tags "$url"; then
    status+=(OK)
  else
    status+=(FAIL)
  fi
  names+=("$name")
done < "$list"

(( ${#names[@]} )) || { echo "no mirrors matched: ${want[*]}" >&2; exit 2; }

echo
printf '%-12s %s\n' MIRROR RESULT
fail=0
for i in "${!names[@]}"; do
  printf '%-12s %s\n' "${names[$i]}" "${status[$i]}"
  [[ ${status[$i]} == OK ]] || fail=1
done
(( dry )) && echo "(dry run: nothing was fetched or pushed)"
exit "$fail"
