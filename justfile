# List the recipes.
default:
    @just --list

# Run CI's checks on pull request PR's head here and post them to the PR as statuses.
pr-check PR:
    scripts/pr-check.sh {{PR}}
