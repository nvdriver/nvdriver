#!/usr/bin/env bash
# Pull upstream nvdriver master into the fork with minimal conflict surface.
#
# The fork keeps its whole divergence as ONE squashed commit on top of the
# upstream tip (see docs/FORK_DIVERGENCES.md). This script:
#   1. fetches origin/master,
#   2. rebases the fork divergence commit onto the new upstream tip,
#   3. runs the build + gates,
#   4. leaves the tree ready to review/commit.
#
# Because the divergence is a single commit touching a small, known set of
# files, a rebase is a single 3-way merge with a bounded conflict surface.
# Conflicts, if any, are confined to the files listed in FORK_DIVERGENCES.md.
#
# Usage: tools/pull-upstream.sh [--no-build]
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

BRANCH="${FORK_BRANCH:-perf-0.4.0-clean}"
UPSTREAM="${UPSTREAM_REMOTE:-origin}"
UP_BRANCH="${UPSTREAM_BRANCH:-master}"

DO_BUILD=1
for arg in "$@"; do
    case "$arg" in
        --no-build) DO_BUILD=0 ;;
        -h|--help) sed -n '2,16p' "$0"; exit 0 ;;
        *) echo "unknown arg: $arg" >&2; exit 2 ;;
    esac
done

echo "== fetching $UPSTREAM/$UP_BRANCH =="
git fetch "$UPSTREAM" "$UP_BRANCH"

BASE="$(git merge-base HEAD "$UPSTREAM/$UP_BRANCH")"
NEW_TIP="$(git rev-parse "$UPSTREAM/$UP_BRANCH")"
echo "== merge-base: $BASE"
echo "== upstream tip: $NEW_TIP"

if [ "$BASE" = "$NEW_TIP" ]; then
    echo "== already up to date with $UPSTREAM/$UP_BRANCH; nothing to do."
    exit 0
fi

# The fork divergence is every commit on HEAD that is not on upstream, i.e. the
# single squashed commit on top of the old base. Rebase those onto the new tip.
AHEAD="$(git rev-list --count "$UPSTREAM/$UP_BRANCH"..HEAD)"
echo "== fork commits ahead of upstream: $AHEAD"
if [ "$AHEAD" -ne 1 ]; then
    echo "!! expected exactly 1 fork commit on top of upstream, found $AHEAD." >&2
    echo "!! the fork history is not a single squashed divergence commit." >&2
    echo "!! re-squash first (see docs/FORK_DIVERGENCES.md), then re-run." >&2
    exit 1
fi

echo "== rebasing fork divergence onto $UPSTREAM/$UP_BRANCH =="
if ! git rebase "$UPSTREAM/$UP_BRANCH"; then
    echo "" >&2
    echo "!! rebase hit conflicts. Resolve them, then:" >&2
    echo "!!   git add <files> && git rebase --continue" >&2
    echo "!! Conflicts are confined to the files in docs/FORK_DIVERGENCES.md." >&2
    echo "!! To abort: git rebase --abort" >&2
    exit 1
fi

echo "== rebase clean. New HEAD: $(git rev-parse --short HEAD) =="

if [ "$DO_BUILD" -eq 1 ]; then
    echo "== building modules =="
    LLVM=1 make modules -j16
    echo "== module gate =="
    python3 tools/check_kernel_module.py
    echo "== restoring codegen report touched by the build =="
    git restore reports/kernel-module-codegen-validation.json 2>/dev/null || true
    echo "== full check =="
    NV_RS_ANALYSIS_ROOT=/nonexistent make check
fi

echo ""
echo "== done. Review, then push: git push fork $BRANCH =="
echo "== (use --force-with-lease: the rebase rewrote the fork commit) =="
