#!/usr/bin/env bash
# Build, serve or check the website in site/ (Zola).
#
#   scripts/build-site.sh build [zola build options]
#   scripts/build-site.sh serve [zola serve options]
#   scripts/build-site.sh check [zola check options]
#
# The brand files are never copied into the repository twice: docs/media/Logo/ is the
# one source (docs/media/design.md), and this script copies the logo and favicon into
# site/static/brand/ (git-ignored) before running Zola. The Pages workflow calls this
# script, so it needs nothing but bash and zola. ZOLA names another binary.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
site="$root/site"
zola="${ZOLA:-zola}"

command="${1:-build}"
shift || true

case "$command" in
  build | serve | check) ;;
  *)
    echo "usage: $0 build|serve|check [zola options]" >&2
    exit 2
    ;;
esac

if ! command -v "$zola" > /dev/null; then
  echo "zola not found: install it (https://www.getzola.org/documentation/getting-started/installation/) or set ZOLA" >&2
  exit 1
fi

brand="$site/static/brand"
rm -rf "$brand"   # generated: only what the loop below copies
mkdir -p "$brand"
for file in jenny-logo.svg jenny-logo.ico; do
  cp "$root/docs/media/Logo/$file" "$brand/$file"
done

cd "$site"
exec "$zola" "$command" "$@"
