#!/usr/bin/env bash
# Build Openterface Linux packages inside Docker containers on a Linux host
# (with Docker installed). Reproduces the package-linux.yml CI builds locally.
#
# Usage:
#   packaging/docker/build-in-docker.sh [all|ubuntu|arch] [--rebuild]
#
#   all      build Ubuntu (.deb/.rpm/.AppImage) and Arch (.pkg.tar.zst) packages
#   ubuntu   build only .deb, .rpm and .AppImage
#   arch     build only the Arch Linux package
#   --rebuild  force rebuilding the Docker images (no layer cache reuse)
#
# Environment:
#   OPENTERFACE_RUN_TESTS=1   run cargo fmt/clippy/test in the Ubuntu container
#   OPENTERFACE_DOCKER        docker executable (default: docker; e.g. "sudo docker")
#   OPENTERFACE_DOCKER_CACHE  cache root (default: ${XDG_CACHE_HOME:-$HOME/.cache}/openterface-docker)
#
# Outputs to <repo>/dist/linux/.
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

TARGETS=()
REBUILD=0
for arg in "$@"; do
    case "$arg" in
        all | ubuntu | arch) TARGETS+=("$arg") ;;
        --rebuild) REBUILD=1 ;;
        *)
            echo "usage: $0 [all|ubuntu|arch] [--rebuild]" >&2
            exit 2
            ;;
    esac
done
if [ "${#TARGETS[@]}" -eq 0 ]; then
    TARGETS=(all)
fi

DOCKER="${OPENTERFACE_DOCKER:-docker}"
CACHE_ROOT="${OPENTERFACE_DOCKER_CACHE:-${XDG_CACHE_HOME:-$HOME/.cache}/openterface-docker}"
DIST_DIR="$ROOT/dist/linux"
mkdir -p "$CACHE_ROOT/cargo" "$CACHE_ROOT/target-ubuntu" "$CACHE_ROOT/target-arch" "$DIST_DIR"

# shellcheck disable=SC2086
$DOCKER info >/dev/null 2>&1 || {
    echo "Docker daemon is not accessible with '$DOCKER'." >&2
    echo "Make sure Docker is running and the current user is in the 'docker' group," >&2
    echo "or pass OPENTERFACE_DOCKER='sudo docker'." >&2
    exit 1
}

if [ ! -f third_party/Openterface_Core/include/openterface/core.h ]; then
    echo "missing submodule third_party/Openterface_Core; run: git submodule update --init --recursive" >&2
    exit 1
fi

HOST_UID="$(id -u)"
HOST_GID="$(id -g)"

ensure_image() {
    local name="$1" dockerfile="$2"
    # shellcheck disable=SC2086
    if [ "$REBUILD" = "1" ] || ! $DOCKER image inspect "$name" >/dev/null 2>&1; then
        echo "==> Building Docker image $name"
        # shellcheck disable=SC2086
        $DOCKER build \
            --build-arg "HOST_UID=${HOST_UID}" \
            -f "$dockerfile" \
            -t "$name" \
            packaging/docker
    else
        echo "==> Reusing Docker image $name (pass --rebuild to rebuild)"
    fi
}

run_ubuntu() {
    ensure_image "openterface-pkg-ubuntu:22.04" "packaging/docker/Dockerfile.ubuntu"
    echo "==> Building .deb, .rpm and .AppImage in Ubuntu 22.04 container"
    # Source tree is mounted read-only; target, cargo registry and output are writable.
    # shellcheck disable=SC2086
    $DOCKER run --rm \
        --user "${HOST_UID}:${HOST_GID}" \
        -e "HOME=/home/builder" \
        -e "CARGO_TARGET_DIR=/build/target" \
        -e "OPENTERFACE_DIST_DIR=/out" \
        -e "OPENTERFACE_RUN_TESTS=${OPENTERFACE_RUN_TESTS:-0}" \
        -e "CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse" \
        -v "$ROOT:/src:ro" \
        -v "$CACHE_ROOT/cargo:/home/builder/.cargo" \
        -v "$CACHE_ROOT/target-ubuntu:/build/target" \
        -v "$DIST_DIR:/out" \
        "openterface-pkg-ubuntu:22.04"
}

run_arch() {
    ensure_image "openterface-pkg-arch:latest" "packaging/docker/Dockerfile.arch"
    echo "==> Building .pkg.tar.zst in Arch Linux container"
    # Arch container runs as root (makepkg needs a non-root builder user with sudo).
    # shellcheck disable=SC2086
    $DOCKER run --rm \
        -e "OPENTERFACE_DIST_DIR=/out" \
        -v "$ROOT:/src:ro" \
        -v "$DIST_DIR:/out" \
        "openterface-pkg-arch:latest"
}

for target in "${TARGETS[@]}"; do
    case "$target" in
        all)
            run_ubuntu
            run_arch
            ;;
        ubuntu) run_ubuntu ;;
        arch) run_arch ;;
    esac
done

echo "==> Artifacts in $DIST_DIR"
ls -lh "$DIST_DIR"
