#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
# Validation row N0 of docs/specs/simics-python-discovery.md. Public 2026-42 bundle; the build must fail with the step 4 error.
ROW_ID=N0 ROW_UBUNTU=22.04 ROW_HOST_PYTHON=no ROW_BASE_VERSION=7.113.0 ROW_EXPECT_SOURCE=none ROW_EXPECT_LIBPY=
ROW_EXPECT_PKGS="1000-7.113.0" ROW_FORBID_PKGS="1033" ROW_PKG_MODE=bundle ROW_STRAY=0 ROW_ENV=""
export ROW_ID ROW_UBUNTU ROW_HOST_PYTHON ROW_BASE_VERSION ROW_EXPECT_SOURCE ROW_EXPECT_LIBPY
export ROW_EXPECT_PKGS ROW_FORBID_PKGS ROW_PKG_MODE ROW_STRAY ROW_ENV
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"
run_row "$@"
