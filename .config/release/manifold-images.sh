#!/usr/bin/env bash
# The release service starts the build under this name.
exec python3 "$(dirname "${BASH_SOURCE[0]}")/manifold_images.py" "$@"
