#!/bin/bash
# Copyright (C) 2024 Intel Corporation
# SPDX-License-Identifier: Apache-2.0
#
# Container side of a Python discovery validation row: Isolation-internal setup, Preconditions and
# Checks 1-7 of docs/specs/simics-python-discovery.md. Configured by the ROW_* variables that
# common.sh passes in. Do not run on a developer host: it installs Simics and writes under / .

# Parse `ispm packages --list-installed` output (stdin) into sorted "<number>-<version>" lines.
# shortcut: assumes the line has a package number then a x.y.z version; fix when the real format differs.
parse_installed() {
    awk '$1 ~ /^[0-9][0-9][0-9][0-9][0-9]?$/ { for (k = 2; k <= NF; k++) if ($k ~ /^[0-9]+[.][0-9]+[.][0-9]+$/) { print $1 "-" $k; break } }' | sort -u
}

# Classify the `Using Python environment: ... source: X ...` lines (stdin) to Bundled|1033|Host|Override.
# Prints one name per distinct value, so more than one line of output means the build disagreed with itself.
python_source() {
    grep -h 'Using Python environment' | sed -nE 's/.*source: *([^,}]*).*/\1/p' | while read -r s; do
        case ${s,,} in
            *1033*) echo 1033 ;; *bundled*) echo Bundled ;; *host*) echo Host ;;
            *override*) echo Override ;; *) echo "unknown:${s}" ;;
        esac
    done | sort -u
}

# "libpython3.12.so.1.0" -> "3.12", from `readelf -d` output (stdin). One version per distinct NEEDED.
needed_libpython() {
    sed -nE 's/.*NEEDED.*\[libpython([0-9]+\.[0-9]+)\.so.*/\1/p' | sort -u
}

# "Python version: 3.10.12" (stdin) -> "3.10".
simics_python_version() {
    sed -nE 's/^ *Python version: *([0-9]+\.[0-9]+).*/\1/p' | head -n1
}

[ "${INNER_SOURCE_ONLY:-0}" = 1 ] && return 0 2>/dev/null

set -uo pipefail
fail() { echo "FAIL [${ROW_ID}]: $*" >&2; exit 1; }
ok() { echo "ok   [${ROW_ID}]: $*"; }

INSTALL=/simics-install
BASE="${INSTALL}/simics-${ROW_BASE_VERSION}"
STRAY=/opt/stray-ispm
WORK=/work/tsffs
PROJECT=/work/project
export SIMICS_BASE="${BASE}"
ISPM_FLAGS=(--non-interactive --trust-insecure-packages)

# ---- Simics install, from the mounted files only ----
mkdir -p /opt/ispm "${INSTALL}" /work
tar -C /opt/ispm --strip-components=1 -xf /inputs/ispm.tar.gz || fail "cannot unpack ISPM"
export PATH="/opt/ispm:${PATH}"
ispm settings install-dir "${INSTALL}" || fail "ispm settings install-dir"
# N0: Base 7.113 compiles its Python cache at install time and needs a Python then; remove it before the checks.
if [ "${ROW_EXPECT_SOURCE}" = none ]; then apt-get update -qq && apt-get install -y -qq --no-install-recommends python3 >/dev/null; fi
if [ "${ROW_PKG_MODE}" = bundle ]; then
    ispm packages --install-bundle /inputs/bundle.ispm "${ISPM_FLAGS[@]}" || fail "bundle install"
else
    # one ispm call per file: with several files in one call only the first was installed
    # 1033 first: Base compiles its Python cache at install time and needs a Python then
    mapfile -t pkgs < <(find /inputs/packages -name '*.ispm' | sort | awk '/pkg-1033-/ {print; next} {o = o $0 "\n"} END {printf "%s", o}')
    for f in "${pkgs[@]}"; do ispm packages -i "${f}" "${ISPM_FLAGS[@]}" || fail "package install ${f}"; done
fi
if [ "${ROW_EXPECT_SOURCE}" = none ]; then apt-get purge -y -qq python3 python3-minimal python3.10 python3.10-minimal libpython3.10-minimal libpython3.10-stdlib >/dev/null 2>&1; fi
if [ "${ROW_STRAY}" = 1 ]; then
    mkdir -p "${STRAY}"
    ispm packages -i /inputs/stray/*.ispm --install-dir "${STRAY}" "${ISPM_FLAGS[@]}" || fail "stray install"
fi

# ---- Preconditions ----
installed=$(ispm packages --list-installed | parse_installed)
for p in ${ROW_EXPECT_PKGS}; do
    case ${p} in
        *-*) grep -qx "${p}" <<<"${installed}" || fail "package ${p} not installed; have: ${installed}" ;;
        *) grep -q "^${p}-" <<<"${installed}" || fail "package ${p} not installed; have: ${installed}" ;;
    esac
done
for p in ${ROW_FORBID_PKGS}; do
    grep -q "^${p}-" <<<"${installed}" && fail "package ${p} must not be installed"
done
# Exactly the row's packages when it installs individual files (a bundle's full contents are not enumerated).
if [ "${ROW_PKG_MODE}" = files ] && [ "${ROW_STRAY}" != 1 ]; then
    want=$(for p in ${ROW_EXPECT_PKGS}; do echo "${p}"; done | sort -u)
    [ "${installed}" = "${want}" ] || fail "installed packages differ from the row's. want: ${want} have: ${installed}"
fi
if [ "${ROW_STRAY}" = 1 ]; then
    [ -n "$(find "${STRAY}" -maxdepth 1 -name 'simics-python-*' 2>/dev/null)" ] || fail "stray 1033 missing in ${STRAY}"
fi
if command -v python3 >/dev/null; then
    [ "${ROW_HOST_PYTHON}" = yes ] || fail "python3 is on PATH in a row that must not have it"
else
    [ "${ROW_HOST_PYTHON}" = no ] || fail "python3 is missing in a host-Python row"
fi
# shellcheck disable=SC2086
allowed=" ${ROW_ENV:-} "
while IFS='=' read -r name value; do
    case ${name} in SIMICS_BASE) ;; SIMICS_* | PYTHON*)
        grep -qF " ${name}=${value} " <<<"${allowed}" || fail "unexpected environment variable ${name}"
        ;;
    esac
done < <(env)
[ -d "${BASE}" ] || fail "Base not found at ${BASE}"
ok "preconditions"

# ---- Check 1: build ----
mkdir -p "${WORK}"
tar -C /src --exclude=./target -cf - . | tar -C "${WORK}" -xf - || fail "cannot copy the source"
cd "${WORK}" || fail "cd ${WORK}"
if [ -d /bindings ]; then
    mkdir -p /work/bindings .cargo && tar -C /bindings --exclude=./target --exclude=./.git -cf - . | tar -C /work/bindings -xf -
    # The checkout is newer than the locked crates.io 0.2.6; relabel so the lockfile accepts the patch.
    BV=$(sed -n 's/^version = "\(.*\)"/\1/p' /work/bindings/Cargo.toml | head -n1)
    find /work/bindings -name Cargo.toml -exec sed -i "s/\"${BV}\"/\"0.2.6\"/g" {} +
    { echo "[patch.crates-io]"; for c in simics simics-api-sys simics-build-utils simics-macro simics-python-utils simics-package simics-sign simics-test ispm-wrapper; do echo "$c = { path = \"/work/bindings/$c\" }"; done; } >> .cargo/config.toml
fi
cargo simics-build -r 2>&1 | tee /work/build.log
build_rc=${PIPESTATUS[0]}
if [ "${ROW_EXPECT_SOURCE}" = none ]; then
    # N0: the build must fail with the step 4 error and no other.
    [ "${build_rc}" -ne 0 ] || fail "build succeeded but must fail"
    for t in 1033 SIMICS_PYTHON PATH; do
        grep -q "${t}" /work/build.log || fail "build error does not mention ${t}"
    done
    grep -qE "Python environment not found in bundled location|No Python packages found for Simics major" /work/build.log \
        && fail "build failed with the old error, not the step 4 error"
    ok "build failed with the step 4 error"
    exit 0
fi
[ "${build_rc}" -eq 0 ] || fail "cargo simics-build failed"
PKG=$(find target -name 'simics-pkg-31337-*-linux64.ispm' | head -n1)
[ -n "${PKG}" ] || fail "no simics-pkg-31337-*-linux64.ispm produced"
ok "build produced ${PKG}"

# ---- Check 2: source reported (cargo hides dependency warnings, so read the build script outputs too) ----
src=$( { cat /work/build.log; cat target/release/build/*/output 2>/dev/null; } | python_source)
[ -n "${src}" ] || fail "no 'Using Python environment ... source:' line in the build log or build script outputs"
[ "${src}" = "${ROW_EXPECT_SOURCE}" ] || fail "Python source is '${src}', expected ${ROW_EXPECT_SOURCE}"
ok "source ${src}"

# ---- Check 3: linkage matches runtime ----
ispm packages -i "${PKG}" "${ISPM_FLAGS[@]}" || fail "cannot install the built package"
tsffs_ver=$(basename "${PKG}" | sed -E 's/simics-pkg-31337-(.*)-linux64\.ispm/\1/')
proj_pkgs="1000-${ROW_BASE_VERSION} 31337-${tsffs_ver}"
grep -q '^1033-' <<<"${installed}" && [ "${ROW_STRAY}" != 1 ] && proj_pkgs="${proj_pkgs} $(grep '^1033-' <<<"${installed}")"
# QSP packages, when the row installed them as files: the x86_64_magic test needs them in the project
proj_pkgs="${proj_pkgs} $(grep -E "^(1030|2096|8112)-" <<<"${installed}" | tr '\n' ' ')"
# shellcheck disable=SC2086
ispm projects "${PROJECT}" --create ${proj_pkgs} --ignore-existing-files "${ISPM_FLAGS[@]}" || fail "cannot create project"
runtime=$(cd "${PROJECT}" && timeout 300 ./simics -v 2>&1 | simics_python_version)
if [ -z "${runtime}" ]; then
    # Simics 6 and early 7 do not print a Python line in -v; ask the interpreter the project runs.
    runtime=$(cd "${PROJECT}" && ./bin/mini-python -c 'import sys; print("Python version: %d.%d.%d" % sys.version_info[:3])' 2>&1 | simics_python_version)
fi
[ -n "${runtime}" ] || fail "no Python version from ./simics -v or the project's mini-python"
for m in libconfig-interface.so libfuzz-interface.so; do
    files=$(find "${INSTALL}" -name "${m}" -path '*linux64*')
    [ -n "${files}" ] || fail "${m} not found"
    for f in ${files}; do
        got=$(readelf -d "${f}" | needed_libpython)
        [ "${got}" = "${ROW_EXPECT_LIBPY}" ] || fail "${f} needs libpython '${got}', expected ${ROW_EXPECT_LIBPY}"
        [ "${got}" = "${runtime}" ] || fail "${f} needs libpython ${got} but Simics runs Python ${runtime}"
    done
done
ok "interface modules link libpython${runtime}, as Simics runs"

# ---- Check 4: no Python in the core module ----
core=$(find "${INSTALL}" -name libtsffs.so -path '*linux64*')
[ -n "${core}" ] || fail "libtsffs.so not found"
for f in ${core}; do
    readelf -d "${f}" | grep -q 'NEEDED.*libpython' && fail "${f} needs libpython"
    nm -D --undefined-only "${f}" | grep -qE ' _?Py' && fail "${f} has undefined Py* symbols"
done
ok "libtsffs.so has no Python dependency"

# ---- Check 5: loads ----
cat >/work/load.simics <<'EOF'
load-module tsffs
@SIM_create_object(SIM_get_class("tsffs"), "tsffs", [])
@print("TSFFS_CREATED")
EOF
out=$(cd "${PROJECT}" && timeout 300 ./simics -batch-mode /work/load.simics 2>&1) || fail "simics failed to load tsffs: ${out}"
grep -q TSFFS_CREATED <<<"${out}" || fail "tsffs object was not created: ${out}"
ok "load-module and object creation"

(cd "${WORK}/tests/rsrc/x86_64-uefi" && ./build.sh >/work/uefi-build.log 2>&1) || fail "cannot build the x86_64-uefi test artifacts (see /work/uefi-build.log)"

# ---- Checks 6 and 7: Python interface tests, sampling /proc/*/maps meanwhile ----
: >/work/maps.samples
(
    while :; do
        for m in /proc/[0-9]*/maps; do
            pid=${m#/proc/}; pid=${pid%/maps}
            awk -v pid="${pid}" '/libpython/ {print pid, $NF}' "${m}" 2>/dev/null
        done >>/work/maps.samples
        sleep 0.2
    done
) &
sampler=$!
SIMICS_TEST_CLEANUP_EACH=1 SIMICS_TEST_LOCAL_PACKAGES_ONLY=1 \
    cargo test -r --test null_string_args_latest --test x86_64_magic_latest
test_rc=$?
kill "${sampler}" 2>/dev/null
[ "${test_rc}" -eq 0 ] || fail "interface tests failed"
ok "null_string_args_latest and x86_64_magic_latest pass"
[ -s /work/maps.samples ] || fail "no process mapped libpython while the tests ran"
worst=$(sort -u /work/maps.samples | awk '{n[$1]++} END {m=0; for (p in n) if (n[p]>m) m=n[p]; print m}')
[ "${worst}" = 1 ] || fail "a process mapped ${worst} libpython files: $(sort -u /work/maps.samples | tr '\n' ' ')"
ok "one libpython per process"
echo "PASS [${ROW_ID}]"
