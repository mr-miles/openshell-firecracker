#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Print the OpenShell commit the vendored driver's git dependencies resolved to: the one
# vendor/openshell/Cargo.lock records for OPENSHELL_REPO (driver/UPSTREAM.env). With a
# floating pin (OPENSHELL_BRANCH) that is the branch head as of the last `driver:float`;
# with a fixed one it is OPENSHELL_COMMIT. The embedded runtime is built from this commit,
# so the driver and the binaries it embeds always match.
set -euo pipefail
here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# shellcheck source=driver/UPSTREAM.env
. "$here/UPSTREAM.env"
lock="$(dirname "$here")/vendor/openshell/Cargo.lock"
commits="$(grep -o "source = \"git+${OPENSHELL_REPO}?[^#]*#[0-9a-f]\{40\}\"" "$lock" \
    | sed 's/.*#\([0-9a-f]\{40\}\)"$/\1/' | sort -u)"
case "$(printf '%s\n' "$commits" | grep -c .)" in
    1) printf '%s\n' "$commits" ;;
    0) echo "resolved-commit: no ${OPENSHELL_REPO} dependency in $lock" >&2; exit 1 ;;
    *) echo "resolved-commit: $lock resolves ${OPENSHELL_REPO} to several commits:" >&2
       printf '%s\n' "$commits" >&2; exit 1 ;;
esac
