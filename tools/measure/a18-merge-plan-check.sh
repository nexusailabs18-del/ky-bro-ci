#!/usr/bin/env bash
# a18-merge-plan-check.sh — verify the A18 merge plan against the current tree.
#
# Read-only against the repo: every step is a query (merge-base, merge-tree,
# rev-parse) except the patch step, which runs in a throwaway clone under $TMP.
# No ref, index or worktree of the repo is touched.
#
# Checks:
#   1 TARGET-ANCESTOR  the release target (default main) is an ancestor of HEAD,
#                      so the plan is a fast-forward, not a merge
#   2 LINEAR           no merge commits in target..HEAD
#   3 MERGE-TREE       `git merge-tree --write-tree HEAD <target>` == HEAD's tree
#                      (a merge would produce exactly HEAD, no conflicts)
#   4 STEP-TREES       print commit + tree sha for every step, in order
#   5 PATCH-STEP       in a scratch clone: `git apply --check` the plan's patch,
#                      apply it, and report the resulting tree sha
#
# Exit: 0 every check passes · 1 a check failed · 2 usage/environment

set -u
REPO="${1:-/workspace/project/ky-bro-ci}"
TARGET="${2:-cdcc7fee}"
PATCH="${3:-/workspace/subagents/lanes/L1/a13-vis-force.diff}"
EXPECT_PATCH_TREE="${4:-}"

[ -d "$REPO/.git" ] || { echo "a18: not a git repo: $REPO" >&2; exit 2; }
cd "$REPO" || exit 2
RC=0
ok()  { printf 'PASS  %s\n' "$*"; }
bad() { printf 'FAIL  %s\n' "$*"; RC=1; }

# 1 --------------------------------------------------------------------------
if git merge-base --is-ancestor "$TARGET" HEAD; then
  ok "1 TARGET-ANCESTOR  $(git rev-parse --short $TARGET) is an ancestor of HEAD ($(git rev-parse --short HEAD)) -> fast-forward"
else
  bad "1 TARGET-ANCESTOR  $TARGET is not an ancestor of HEAD -> a real merge is required"
fi

# 2 --------------------------------------------------------------------------
N_MERGES="$(git log --merges --oneline "$TARGET"..HEAD | wc -l)"
if [ "$N_MERGES" = 0 ]; then
  ok "2 LINEAR           $(git rev-list --count "$TARGET"..HEAD) commits, 0 merge commits"
else
  bad "2 LINEAR           $N_MERGES merge commits in $TARGET..HEAD"
fi

# 3 --------------------------------------------------------------------------
HEAD_TREE="$(git rev-parse HEAD^{tree})"
MT="$(git merge-tree --write-tree HEAD "$TARGET" 2>/dev/null | head -1)"
if [ "$MT" = "$HEAD_TREE" ]; then
  ok "3 MERGE-TREE       merge-tree writes $(git rev-parse --short $MT) == HEAD tree (no conflicts)"
else
  bad "3 MERGE-TREE       merge-tree wrote ${MT:-<error>}, HEAD tree is $HEAD_TREE"
fi

# 4 --------------------------------------------------------------------------
echo "      step  commit   tree      subject"
n=0
while read -r c t s; do
  n=$((n + 1))
  printf '      %-5s %-8s %-9s %s\n' "$n" "$c" "${t:0:8}" "$s"
done < <(git log --reverse --format='%h %T %s' "$TARGET"..HEAD)
[ "$n" -gt 0 ] && ok "4 STEP-TREES       $n steps listed, each a fast-forward target" || bad "4 STEP-TREES       no commits between $TARGET and HEAD"

# 5 --------------------------------------------------------------------------
if [ -f "$PATCH" ]; then
  SCRATCH="$(mktemp -d "${TMPDIR:-/tmp}/a18.XXXXXX")" || exit 2
  trap 'rm -rf "$SCRATCH"' EXIT
  if git clone --no-hardlinks -q "$REPO" "$SCRATCH/repo" 2>/dev/null; then
    if git -C "$SCRATCH/repo" apply --check "$PATCH" 2>"$SCRATCH/err"; then
      git -C "$SCRATCH/repo" apply "$PATCH" && git -C "$SCRATCH/repo" add -A
      PT="$(git -C "$SCRATCH/repo" write-tree)"
      ok "5 PATCH-STEP       $(basename "$PATCH") applies; tree after apply $(git rev-parse --short "$PT")"
      if [ -n "$EXPECT_PATCH_TREE" ] && [ "${PT:0:7}" != "${EXPECT_PATCH_TREE:0:7}" ]; then
        bad "5 PATCH-STEP       expected tree $EXPECT_PATCH_TREE, got $PT"
      fi
    else
      bad "5 PATCH-STEP       $(basename "$PATCH") does not apply: $(head -1 "$SCRATCH/err")"
    fi
  else
    bad "5 PATCH-STEP       could not clone $REPO into $SCRATCH"
  fi
else
  echo "SKIP  5 PATCH-STEP       no patch at $PATCH"
fi

[ "$RC" = 0 ] && echo "PLAN CHECK PASS" || echo "PLAN CHECK FAIL"
exit "$RC"
