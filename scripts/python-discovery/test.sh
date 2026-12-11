#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
#
# Self-test for the validation scripts: needs no Docker or Simics. Checks the output parsers on
# fixtures and the isolation properties of every row in --dry-run mode.

DIR=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" &>/dev/null && pwd)
failures=0
check() { # description, command...
    local d=$1; shift
    if "$@" >/dev/null 2>&1; then echo "ok   ${d}"; else echo "FAIL ${d}"; failures=$((failures + 1)); fi
}
eq() { [ "$1" = "$2" ]; }

INNER_SOURCE_ONLY=1 . "${DIR}/inner.sh"

# Parsers
check "source Host" eq "$(echo 'warning: Using Python environment: PythonEnvironment { version: 3.10, source: Host, x: y }' | python_source)" Host
check "source 1033" eq "$(echo 'Using Python environment: PythonEnvironment { source: Package1033, a: b }' | python_source)" 1033
check "source disagreement is two lines" eq "$(printf 'Using Python environment: { source: Host }\nUsing Python environment: { source: Bundled }\n' | python_source | wc -l)" 2
check "source none" eq "$(echo 'nothing' | python_source)" ""
check "needed libpython" eq "$(echo ' 0x0000000000000001 (NEEDED) Shared library: [libpython3.12.so.1.0]' | needed_libpython)" 3.12
check "no libpython" eq "$(echo ' 0x1 (NEEDED) Shared library: [libc.so.6]' | needed_libpython)" ""
check "simics -v version" eq "$(printf 'Foo\n  Python version: 3.10.12\n' | simics_python_version)" 3.10
check "installed parse" eq "$(printf '  1000  Simics-Base  7.113.0 build 7184\n' | parse_installed)" 1000-7.113.0

# Every row, dry run
rows=(S6 E7 P7-old P7-new H7-310 H7-312 M1 M2 N0 O1)
for r in "${rows[@]}"; do
    out=$(env SIMICS_BASE=/leak PYTHONPATH=/leak "${DIR}/${r}.sh" --dry-run 2>&1)
    check "${r}: runs" test -n "${out}"
    # shellcheck disable=SC2016
    check "${r}: pinned image digest" grep -qE '^FROM ubuntu:2[24]\.04@sha256:[0-9a-f]{64}$' <<<"${out}"
    # shellcheck disable=SC2016
    check "${r}: --no-install-recommends" grep -q -- '--no-install-recommends' <<<"${out}"
    # shellcheck disable=SC2016
    check "${r}: read-only mounts, no host home" bash -c 'run=$(grep "^+ docker run" <<<"$1"); ! grep -qE "/\.simics|/\.cargo|~/" <<<"${run}" && [ "$(grep -o " -v " <<<"${run}" | wc -l)" -eq "$(grep -o ":ro " <<<"${run}" | wc -l)" ]' _ "${out}"
    # shellcheck disable=SC2016
    check "${r}: no leaked host environment" bash -c '! grep -q "/leak" <<<"$1"' _ "${out}"
    check "${r}: container removed" grep -q 'docker run --rm' <<<"${out}"
    check "${r}: image removed" grep -q 'docker rmi' <<<"${out}"
done
check "H7-312 uses Ubuntu 24.04" grep -q 'FROM ubuntu:24.04@' < <("${DIR}/H7-312.sh" --dry-run)
# shellcheck disable=SC2016
check "N0 has no python3 package" bash -c '! grep -q "python3-dev" < <("$1" --dry-run)' _ "${DIR}/N0.sh"
# shellcheck disable=SC2016
check "M1 sets SIMICS_PYTHON" grep -q -- '-e SIMICS_PYTHON=/usr/bin/python3.12' < <("${DIR}/M1.sh" --dry-run)
# shellcheck disable=SC2016
check "missing --inputs fails" bash -c '! "$1" >/dev/null 2>&1' _ "${DIR}/S6.sh"
check "inner.sh syntax" bash -n "${DIR}/inner.sh"
check "common.sh syntax" bash -n "${DIR}/common.sh"
if command -v shellcheck >/dev/null; then
    check "shellcheck" shellcheck -x "${DIR}"/*.sh
else
    echo "skip shellcheck (not installed)"
fi

if [ "${failures}" -eq 0 ]; then echo "all passed"; else echo "${failures} failed"; exit 1; fi
