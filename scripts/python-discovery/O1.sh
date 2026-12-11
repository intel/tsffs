#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
# Validation row O1 of docs/specs/simics-python-discovery.md. Public 2026-42 bundle.
ROW_ID=O1 ROW_UBUNTU=22.04 ROW_HOST_PYTHON=yes ROW_BASE_VERSION=7.113.0 ROW_EXPECT_SOURCE=Override ROW_EXPECT_LIBPY=3.10
ROW_EXPECT_PKGS="1000-7.113.0" ROW_FORBID_PKGS="1033" ROW_PKG_MODE=bundle ROW_STRAY=0 ROW_ENV="PYTHON3_INCLUDE=-I/usr/include/python3.10 PYTHON3_LDFLAGS=/usr/lib/x86_64-linux-gnu/libpython3.10.so"
export ROW_ID ROW_UBUNTU ROW_HOST_PYTHON ROW_BASE_VERSION ROW_EXPECT_SOURCE ROW_EXPECT_LIBPY
export ROW_EXPECT_PKGS ROW_FORBID_PKGS ROW_PKG_MODE ROW_STRAY ROW_ENV
. "$(dirname -- "${BASH_SOURCE[0]}")/common.sh"
run_row "$@"
