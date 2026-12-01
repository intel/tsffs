// Copyright (C) 2024 Intel Corporation
// SPDX-License-Identifier: Apache-2.0

//! Fuzzing (not repro) with the manual `start_without_buffer` / `stop` API over many
//! iterations, in the calling patterns that used to deadlock or misreport results.

use anyhow::Result;
use command_ext::CommandExtError;
use indoc::{formatdoc, indoc};
use ispm_wrapper::data::ProjectPackage;
use simics_test::TestEnvSpec;
use std::path::PathBuf;

/// Starts with `start_without_buffer` on the start magic of the test application and
/// writes the testcase into its buffer. `STOP_FROM_STOPPED_HAP` instead ends the
/// execution with `stop()` from a `Core_Simulation_Stopped` callback, after stopping the
/// simulation at the stop magic like a core breakpoint would.
const HARNESS: &str = indoc! {r#"
    import faulthandler
    import conf
    import simics

    # A deadlock holds the GIL, so a Python timer could not end it
    faulthandler.dump_traceback_later(500, exit=True)

    MAGIC_START = 1
    MAGIC_STOP = 4
    BUFFER_SIZE = 64
    starts = 0
    user_stop = False


    def on_magic(_data, cpu, number):
        global starts, user_stop
        if number == MAGIC_START:
            starts += 1
            testcase = bytes(conf.tsffs.iface.fuzz.start_without_buffer(cpu))
            # The start reached again within the same execution
            assert bytes(conf.tsffs.iface.fuzz.start_without_buffer(cpu)) == testcase
            registers = cpu.iface.int_register
            buffer = cpu.iface.processor_info.logical_to_physical(
                registers.read(registers.get_number("rsi")), simics.Sim_Access_Write
            )
            for offset, byte in enumerate(testcase[:BUFFER_SIZE]):
                simics.SIM_write_phys_memory(cpu, buffer.address + offset, byte, 1)
        elif number == MAGIC_STOP and STOP_FROM_STOPPED_HAP:
            user_stop = True
            simics.SIM_break_simulation("dispatch confirmed")


    def on_stopped(_data, _obj, _exception, _message):
        global user_stop
        if user_stop:
            user_stop = False
            conf.tsffs.iface.fuzz.stop()
            print("TSFFS_STOP_RETURNED")


    simics.SIM_hap_add_callback("Core_Magic_Instruction", on_magic, None)
    simics.SIM_hap_add_callback("Core_Simulation_Stopped", on_stopped, None)
"#};

fn run(
    name: &str,
    stop_from_stopped_hap: bool,
    config: &str,
) -> Result<std::result::Result<std::process::Output, CommandExtError>> {
    Ok(TestEnvSpec::builder()
        .name(name)
        .package_crates([PathBuf::from(env!("CARGO_MANIFEST_DIR"))])
        .packages([
            ProjectPackage::builder()
                .package_number(1000)
                .version("latest")
                .build(),
            ProjectPackage::builder()
                .package_number(1030)
                .version("latest")
                .build(),
            ProjectPackage::builder()
                .package_number(2096)
                .version("latest")
                .build(),
            ProjectPackage::builder()
                .package_number(8112)
                .version("latest")
                .build(),
        ])
        .cargo_target_tmpdir(env!("CARGO_TARGET_TMPDIR"))
        .directories([PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("rsrc")
            .join("x86_64-uefi-edk2")])
        // The first byte of a testcase selects the path of the test application: 'A' is an
        // invalid opcode, 'C' a page fault, anything else returns normally.
        .files([
            ("harness.py".to_string(), HARNESS.as_bytes().to_vec()),
            ("corpus/normal".to_string(), b"Zdefault".to_vec()),
            ("corpus/pagefault".to_string(), b"C".to_vec()),
            ("corpus/invalid_opcode".to_string(), b"A".to_vec()),
        ])
        .build()
        .to_env()?
        .test(formatdoc! {r#"
            load-module tsffs
            init-tsffs

            @tsffs.log_level = 2
            @tsffs.start_on_harness = False
            @tsffs.exceptions = [14, 6]
            @tsffs.generate_random_corpus = False
            @tsffs.quit_on_iteration_limit = False
            {config}

            @STOP_FROM_STOPPED_HAP = {stop_from_stopped_hap}
            run-script "%simics%/harness.py"

            load-target "qsp-x86/uefi-shell" namespace = qsp machine:hardware:storage:disk0:image = "minimal_boot_disk.craff"

            script-branch {{
                bp.time.wait-for seconds = 15
                qsp.serconsole.con.input "\n"
                bp.time.wait-for seconds = .5
                qsp.serconsole.con.input "FS0:\n"
                bp.time.wait-for seconds = .5
                local $manager = (start-agent-manager)
                qsp.serconsole.con.input ("SimicsAgent.efi --download " + (lookup-file "%simics%/test.efi") + "\n")
                bp.time.wait-for seconds = .5
                qsp.serconsole.con.input "test.efi\n"
            }}

            run
            @print(f"TSFFS_STARTS {{starts}}")
        "#, stop_from_stopped_hap = if stop_from_stopped_hap { "True" } else { "False" }}))
}

/// The start reached twice in an execution used to wait forever for a second testcase.
/// With snapshot restores disabled, the application returns to the shell after a normal
/// stop and the next execution times out without reaching the start: that timeout used to
/// be reported as a hang of the next testcase, which then ran under the wrong result.
#[test]
#[cfg_attr(miri, ignore)]
fn test_x86_64_edk2_manual_no_buffer_latest() -> Result<()> {
    let output = run(
        "test_x86_64_edk2_manual_no_buffer_latest",
        false,
        indoc! {r#"
            @tsffs.stop_on_harness = True
            @tsffs.timeout = 1.0
            @tsffs.snapshot_restore_interval = 0
            @tsffs.iteration_limit = 12
        "#},
    )??;
    let output = String::from_utf8_lossy(&output.stdout);
    println!("{output}");

    assert!(
        output.contains("Configured iteration count 12 reached"),
        "The iteration limit was not reached"
    );
    assert!(
        output.contains("TSFFS_STARTS 12"),
        "Every execution must run a testcase handed out by start_without_buffer"
    );
    assert!(
        output.contains("hangs: 0,"),
        "An execution that did not run a testcase was reported as a hang"
    );

    Ok(())
}

/// `stop()` from a `Core_Simulation_Stopped` callback used to return without effect, and
/// the next `start_without_buffer` then waited forever for a testcase.
#[test]
#[cfg_attr(miri, ignore)]
fn test_x86_64_edk2_manual_no_buffer_stop_while_stopped_latest() -> Result<()> {
    let result = run(
        "test_x86_64_edk2_manual_no_buffer_stop_while_stopped_latest",
        true,
        indoc! {r#"
            @tsffs.stop_on_harness = False
            @tsffs.timeout = 3.0
            @tsffs.shutdown_on_stop_without_reason = False
        "#},
    )?;

    // Interface errors abort Simics via the generated `.expect()`
    let Err(CommandExtError::Check { stdout, stderr, .. }) = result else {
        anyhow::bail!("expected Simics to fail, got {result:?}");
    };
    println!("{stdout}\n{stderr}");
    // The message names the refused request, not the placeholder
    anyhow::ensure!(
        (stdout.contains("ManualStop\" was requested while the simulation is stopped")
            || stderr.contains("ManualStop\" was requested while the simulation is stopped"))
            && !stdout.contains("TSFFS_STOP_RETURNED"),
        "stop() while the simulation is stopped must fail with an explanation"
    );

    Ok(())
}
