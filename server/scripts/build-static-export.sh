#!/usr/bin/env bash
# Build the Next.js UI as a static export for the Rust server.
#
# Works on a COPY of the repo, so the Next.js app (including src/app/api) is never modified:
#   * src/app/api is removed from the copy (the Rust server serves /api/*; route handlers
#     cannot be statically exported),
#   * next.config.ts is replaced by a minimal `output: "export"` config (the `headers()` block
#     is not supported by static export; the Rust server sets those headers instead).
#
# Usage:  server/scripts/build-static-export.sh [output-dir]      (default: server/out)
# Needs:  node + pnpm (or npm) and network access to install dependencies.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
OUT="${1:-$ROOT/server/out}"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

echo "copying sources to $WORK"
tar -C "$ROOT" --exclude=./node_modules --exclude=./.next --exclude=./out --exclude=./server --exclude=./.git -cf - . | tar -C "$WORK" -xf -

rm -rf "$WORK/src/app/api"
# Metadata routes (robots.txt, sitemap.xml) are route handlers too: `output: "export"` rejects
# them unless they are marked force-static ("Failed to collect page data for /robots.txt").
for f in "$WORK"/src/app/robots.ts "$WORK"/src/app/sitemap.ts; do
  [ -f "$f" ] && echo 'export const dynamic = "force-static";' >> "$f"
done
cat > "$WORK/next.config.ts" <<'CFG'
import type { NextConfig } from "next";
const nextConfig: NextConfig = {
  output: "export",
  trailingSlash: false,
  images: { unoptimized: true },
  typescript: { ignoreBuildErrors: true },
};
export default nextConfig;
CFG

cd "$WORK"
if command -v pnpm >/dev/null 2>&1; then
  pnpm install --frozen-lockfile || pnpm install
  pnpm exec next build
else
  npm install
  npx next build
fi

rm -rf "$OUT"
cp -r "$WORK/out" "$OUT"
echo "static export written to $OUT"
echo "run:  STATIC_DIR=$OUT PORT=3000 server/target/release/sourceverify-server"
