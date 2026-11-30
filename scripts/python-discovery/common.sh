#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
#
# Host side of a Python discovery validation row (docs/specs/simics-python-discovery.md).
# A row script sets ROW_* variables, sources this file and calls run_row.
# Usage: <row>.sh --inputs DIR [--src DIR] [--dry-run]
#   DIR holds ispm.tar.gz plus bundle.ispm (public rows) or packages/*.ispm (internal rows),
#   and stray/*.ispm for M2. --src defaults to this checkout (tests/rsrc must be populated).
#   --bindings DIR patches crates.io simics-* crates with a simulator-bindings checkout (to test unreleased fixes).
#   --dry-run prints the Dockerfile and docker commands without running anything.

COMMON_DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)
UBUNTU_2204=ubuntu:22.04@sha256:b000e69a50ff940390233025e7a337fb8469b509e2334fa4d018ac30f3e18cdb
UBUNTU_2404=ubuntu:24.04@sha256:562111b88caa79c71391c0c4d3c2114a7d5c35915c20561fd893cb1e07929e6b
PROXY_VARS="http_proxy https_proxy no_proxy HTTP_PROXY HTTPS_PROXY NO_PROXY"
ROW_VARS="ROW_ID ROW_BASE_VERSION ROW_EXPECT_SOURCE ROW_EXPECT_LIBPY ROW_EXPECT_PKGS ROW_FORBID_PKGS
ROW_PKG_MODE ROW_HOST_PYTHON ROW_STRAY ROW_ENV"

run() {
    if [ "${DRY_RUN:-0}" = 1 ]; then echo "+ $*"; else "$@"; fi
}

dockerfile() {
    local base=${UBUNTU_2204} py=""
    [ "${ROW_UBUNTU}" = 24.04 ] && base=${UBUNTU_2404}
    [ "${ROW_HOST_PYTHON}" = yes ] && py="python3 python3-dev python3-venv"
    # --no-install-recommends: the recommends of clang pull in python3, so every row would get a host Python.
    cat <<DOCKERFILE
FROM ${base}
ENV DEBIAN_FRONTEND=noninteractive PATH=/root/.cargo/bin:/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin
RUN apt-get update && apt-get install -y --no-install-recommends \\
    ca-certificates curl build-essential clang libclang-dev lld pkg-config libssl-dev git binutils \\
    cmake make ninja-build xz-utils libatk1.0-0 libcups2 libgtk-3-0 libgbm1 \\
    \$(apt-cache show libasound2t64 >/dev/null 2>&1 && echo libasound2t64 || echo libasound2) ${py} \\
    && rm -rf /var/lib/apt/lists/*
RUN curl --fail -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain 1.90.0 \\
    && cargo install cargo-simics-build --locked
DOCKERFILE
}

run_row() {
    local inputs="" bindings="" src="${COMMON_DIR}/../.." tag v rc=0 args=() bargs=() mounts=()
    DRY_RUN=${DRY_RUN:-0}
    while [ $# -gt 0 ]; do
        case $1 in
            --inputs) inputs=$2; shift 2 ;;
            --src) src=$2; shift 2 ;;
            --bindings) bindings=$2; shift 2 ;;
            --dry-run) DRY_RUN=1; shift ;;
            *) echo "unknown argument: $1" >&2; return 2 ;;
        esac
    done
    if [ -z "${inputs}" ]; then
        if [ "${DRY_RUN}" = 1 ]; then inputs=/INPUTS; else echo "--inputs DIR is required" >&2; return 2; fi
    fi
    if [ "${DRY_RUN}" != 1 ]; then
        inputs=$(cd "${inputs}" && pwd) && src=$(cd "${src}" && pwd) || return 2
    fi
    [ -z "${bindings}" ] || { bindings=$(cd "${bindings}" && pwd) || return 2; mounts+=(-v "${bindings}:/bindings:ro"); }
    tag="tsffs-pydisc-${ROW_ID,,}-$$"
    # Empty environment: only proxy variables and the variables the row sets are passed in.
    for v in ${ROW_VARS}; do args+=(-e "${v}=${!v-}"); done
    for v in ${ROW_ENV-}; do args+=(-e "${v}"); done
    for v in ${PROXY_VARS}; do
        if [ -n "${!v-}" ]; then args+=(-e "${v}=${!v}"); bargs+=(--build-arg "${v}=${!v}"); fi
    done
    if [ "${DRY_RUN}" = 1 ]; then
        echo "# Dockerfile"; dockerfile; echo "# end Dockerfile"
        echo "+ docker build ${bargs[*]} -t ${tag} - < Dockerfile"
    else
        dockerfile | docker build "${bargs[@]}" -t "${tag}" - || return 1
    fi
    run docker run --rm --name "${tag}" "${args[@]}" \
        -v "${inputs}:/inputs:ro" -v "${src}:/src:ro" "${mounts[@]}" \
        -v "${COMMON_DIR}/inner.sh:/inner.sh:ro" "${tag}" bash /inner.sh || rc=$?
    run docker rmi -f "${tag}" || true
    return ${rc}
}
