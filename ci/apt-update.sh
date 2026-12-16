#!/usr/bin/env bash
# Updates apt's lists on a GitHub runner, without Microsoft's repository.
#
# The runner images list packages.microsoft.com beside Ubuntu's archive.
# Nothing here installs from it, and `apt-get update` fails when it does: on
# 2026-12-16 it answered 403, which failed two jobs before their tests ran.
set -euo pipefail
sources=/etc/apt/sources.list.d
# None is left on a job's second call.
for list in "$sources"/*.list "$sources"/*.sources; do
  if [[ -f "$list" ]] && grep -q 'packages\.microsoft\.com' "$list"; then
    sudo rm -- "$list"
  fi
done
sudo apt-get update -qq
