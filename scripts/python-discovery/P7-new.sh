#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
# Validation row P7-new of docs/specs/simics-python-discovery.md. Internal: Base 7.113.0 and 1033 7.21.0 (record the 1033 used if 7.21.0 does not install).
ROW_ID=P7-new ROW_UBUNTU=22.04 ROW_HOST_PYTHON=no ROW_BASE_VERSION=7.113.0 ROW_EXPECT_SOURCE=1033 ROW_EXPECT_LIBPY=3.10
ROW_EXPECT_PKGS="1000-7.113.0 1033-7.21.0 2096-7.66.0 8112-7.36.0 1030-7.25.0" ROW_FORBID_PKGS="" ROW_PKG_MODE=files ROW_STRAY=0 ROW_ENV=""
export ROW_ID ROW_UBUNTU ROW_HOST_PYTHON ROW_BASE_VERSION ROW_EXPECT_SOURCE ROW_EXPECT_LIBPY
export ROW_EXPECT_PKGS ROW_FORBID_PKGS ROW_PKG_MODE ROW_STRAY ROW_ENV
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"
run_row "$@"
