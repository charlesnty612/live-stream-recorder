#!/usr/bin/env bash
# Prints the BtbN FFmpeg build from config/versions.env (the single source shared
# by the Dockerfile and desktop-publish.yml), as KEY=value lines for \$GITHUB_ENV:
#   FFMPEG_TAG / FFMPEG_VERSION / FFMPEG_BRANCH / FFMPEG_COMMIT / FFMPEG_WIN64_SHA256
set -euo pipefail
versions="${1:-config/versions.env}"
if [[ ! -f "$versions" ]]; then
  echo "missing single-source version file: $versions" >&2
  exit 1
fi
set -a; . "$versions"; set +a
: "${FFMPEG_TAG:?}" "${FFMPEG_VERSION:?}" "${FFMPEG_BRANCH:?}" "${FFMPEG_COMMIT:?}" "${FFMPEG_WIN64_SHA256:?}"
echo "FFMPEG_TAG=${FFMPEG_TAG}"
echo "FFMPEG_VERSION=${FFMPEG_VERSION}"
echo "FFMPEG_BRANCH=${FFMPEG_BRANCH}"
echo "FFMPEG_COMMIT=${FFMPEG_COMMIT}"
echo "FFMPEG_WIN64_SHA256=${FFMPEG_WIN64_SHA256}"
