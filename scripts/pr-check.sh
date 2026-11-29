#!/usr/bin/env bash
# Usage: scripts/pr-check.sh PR
#
# Runs CI's checks on pull request PR's head commit on this machine, and
# posts each result to that commit as a GitHub status (local/fmt and clippy,
# local/test, local/install.sh), so the PR lists them with its checks.
#
# The commit is checked out in a scratch worktree, so uncommitted work never
# changes a result. Every run shares one CARGO_TARGET_DIR (PR_CHECK_TARGET,
# default target/pr-check in the main checkout), so runs on several branches
# reuse builds and wait for each other rather than fill the disk. Logs stay
# on this machine (PR_CHECK_LOGS) and are never posted: a status carries only
# pass or fail, a count, and the time.
#
# A pull request from a fork is refused: its code would run here with your
# access. Read it first, then set PR_CHECK_FORKS=1.
# shellcheck disable=SC2329 # cleanup runs from the trap, the steps from $steps
set -euo pipefail

pr=${1:?usage: scripts/pr-check.sh PR}
[[ $pr =~ ^[0-9]+$ ]] || { echo "pr-check: PR must be a number, not $pr" >&2; exit 2; }

common=$(git rev-parse --path-format=absolute --git-common-dir)
main=$(dirname "$common")
repo=$(gh repo view --json nameWithOwner -q .nameWithOwner)
read -r sha head_repo < <(gh pr view "$pr" --repo "$repo" \
	--json headRefOid,headRepository,headRepositoryOwner \
	-q '"\(.headRefOid) \(.headRepositoryOwner.login)/\(.headRepository.name)"')
[[ -n ${sha:-} ]] || { echo "pr-check: could not read #$pr" >&2; exit 1; }

if [[ $head_repo != "$repo" && ${PR_CHECK_FORKS:-} != 1 ]]; then
	echo "pr-check: #$pr comes from $head_repo; its code would run here. Read it, then set PR_CHECK_FORKS=1." >&2
	exit 2
fi

git -C "$main" fetch --quiet origin "pull/$pr/head"
fetched=$(git -C "$main" rev-parse FETCH_HEAD)
[[ $fetched == "$sha" ]] || { echo "pr-check: #$pr moved while fetching ($sha, now $fetched); run it again" >&2; exit 1; }

scratch=$(mktemp -d "${TMPDIR:-/tmp}/pr-check-$pr.XXXXXX")
work=$scratch/tree
git -C "$main" worktree add --quiet --detach "$work" "$sha"
cleanup() {
	git -C "$main" worktree remove --force "$work" 2>/dev/null || true
	rm -rf "$scratch"
}
trap cleanup EXIT

export CARGO_TARGET_DIR=${PR_CHECK_TARGET:-$main/target/pr-check}
logs=${PR_CHECK_LOGS:-$main/target/pr-check-logs/$pr}
mkdir -p "$logs"
host=$(hostname -s)

status() { # CONTEXT STATE DESCRIPTION
	gh api --silent -X POST "repos/$repo/statuses/$sha" \
		-f state="$2" -f context="local/$1" -f description="${3:0:140}"
}

# set -e does not apply inside an `if` condition, so each step chains with &&.
lint() {
	cargo fmt --all -- --check &&
		cargo clippy --workspace --all-targets --locked -- -D warnings
}
tests() { cargo test --workspace --locked; }
install_script() {
	shellcheck install.sh scripts/*.sh && scripts/test-install.sh
}

names=("fmt and clippy" test install.sh)
steps=(lint tests install_script)
for name in "${names[@]}"; do status "$name" pending "running on $host"; done

failed=0
for i in "${!steps[@]}"; do
	name=${names[$i]}
	log=$logs/${name// /-}.log
	start=$SECONDS
	if (cd "$work" && "${steps[$i]}") >"$log" 2>&1; then
		passed=$(awk '/^test result:/ { n += $4 } END { if (n) print n " tests passed, " }' "$log")
		status "$name" success "${passed}on $host in $((SECONDS - start))s"
		echo "pr-check #$pr ${sha:0:7}: $name ok"
	else
		status "$name" failure "failed on $host in $((SECONDS - start))s; the log stays on that machine"
		echo "pr-check #$pr ${sha:0:7}: $name FAILED, log: $log" >&2
		failed=1
	fi
done
exit "$failed"
