#!/usr/bin/env bash
# Fail when a crate outside the workspace resolves from a path (#151).
#
# cargo-deny's sources check (deny.toml) refuses git sources and other registries, but
# skips crates without a source, which is what a path dependency is. A committed
# `[patch.crates-io] topmesys = { path = "../topmesys" }` would therefore pass it. Every
# package that is not a workspace member must come from a registry; cargo-deny then
# checks which one.
#
# Needs cargo and jq. Run from the repository root (`just deny` does).
set -euo pipefail

offenders=$(
  cargo metadata --format-version 1 --all-features --locked \
    | jq -r '. as $m
        | .packages[]
        | select(.source == null)
        | select(.id as $id | $m.workspace_members | index($id) | not)
        | "  \(.name) \(.version) from \(.manifest_path)"'
)

if [[ -n "$offenders" ]]; then
  echo "error: crates outside the workspace resolve from a path (a committed [patch] or path dependency?):" >&2
  echo "$offenders" >&2
  echo "Only crates.io is allowed (deny.toml, [sources]). Remove the path before committing." >&2
  exit 1
fi
echo "registry sources ok: no path crate outside the workspace"
