// Copyright (C) 2024 Intel Corporation
// SPDX-License-Identifier: Apache-2.0

//! Handlers for HAPs in the simulator

use std::time::SystemTime;

use crate::{
    arch::ArchitectureOperations,
    magic::MagicNumber,
    os::DebugInfoConfig,
    state::{SolutionKind, StopReason},
    ManualStartInfo, Tsffs,
};
use anyhow::{anyhow, bail, Result};
use libafl::prelude::ExitKind;
use simics::{
    api::{
        continue_simulation, log_level, object_is_processor, quit, run_alone, set_log_level,
        AsConfObject, ConfObject, GenericTransaction, LogLevel,
    },
    debug, get_processor_number, info, trace, warn,
};

enum IterationControl {
    Continue,
    StopRequested,
}

enum IterationCount {
    NoCount,
    Timeout,
    Solution,
}

enum SnapshotRestoreMode {
    PolicyControlled,
    Always,
}

impl Tsffs {
    fn on_simulation_stopped_magic_start(&mut self, magic_number: MagicNumber) -> Result<()> {
        let first = !self.have_initial_snapshot();

        if first {
            let start_processor = self
                .start_processor()
                .ok_or_else(|| anyhow!("No start processor"))?;
            let start_processor_raw = start_processor.cpu();

            let start_info = match magic_number {
                MagicNumber::StartBufferPtrSizePtr => {
                    start_processor.get_magic_start_buffer_ptr_size_ptr()?
                }
                MagicNumber::StartBufferPtrSizeVal => {
                    start_processor.get_magic_start_buffer_ptr_size_val()?
                }
                MagicNumber::StartBufferPtrSizePtrVal => {
                    start_processor.get_magic_start_buffer_ptr_size_ptr_val()?
                }
                MagicNumber::StopNormal => unreachable!("StopNormal is not handled here"),
                MagicNumber::StopAssert => unreachable!("StopAssert is not handled here"),
            };

            debug!(self.as_conf_object(), "Start info: {start_info:?}");

            self.start_info
                .set(start_info)
                .map_err(|_| anyhow!("Failed to set start size"))?;
            // The fuzzer thread reads the start info (`use_initial_as_corpus`), so it must start
            // after the start info is set
            self.start_fuzzer_thread()?;
            self.start_time
                .set(SystemTime::now())
                .map_err(|_| anyhow!("Failed to set start time"))?;
            self.start_afl_stats()?;
            self.instrument_processors()?;
            self.coverage_enabled = true;
            self.save_initial_snapshot()?;
            // Collect windows coverage info if enabled
            if self.windows && self.symbolic_coverage {
                info!(self.as_conf_object(), "Collecting initial coverage info");
                self.windows_os_info.collect(
                    start_processor_raw,
                    &self.debuginfo_download_directory,
                    &mut DebugInfoConfig {
                        system: self.symbolic_coverage_system,
                        user_debug_info: &self.debug_info,
                        coverage: &mut self.coverage,
                    },
                    &self.source_file_cache,
                )?;
            }
            self.get_and_write_testcase()?;
            self.post_timeout_event()?;
        }

        self.execution_trace.0.clear();

        self.resume_after_start(first)?;

        Ok(())
    }

    fn on_simulation_stopped_magic_assert(&mut self) -> Result<()> {
        self.on_simulation_stopped_solution(SolutionKind::Manual)
    }

    /// Set up the next execution: restore the initial snapshot if asked to, write the next
    /// testcase when there is a buffer to write it to, and arm the timeout.
    pub fn start_next_execution(
        &mut self,
        restore_snapshot: bool,
        missing_start_info_message: &str,
    ) -> Result<()> {
        if restore_snapshot {
            // Restoring the snapshot also restores this object's attributes: keep the
            // `repro_auto_continue` the user has set by now.
            let repro_auto_continue = self.repro_auto_continue;
            self.restore_initial_snapshot()?;
            self.repro_auto_continue = repro_auto_continue;
        }

        // Reset AFL edge chaining state for the next execution.
        self.coverage_prev_loc = 0;

        // Persist testcase bytes when start metadata is available.
        if self.start_info.get().is_some() {
            self.get_and_write_testcase()?;
        } else {
            debug!(self.as_conf_object(), "{missing_start_info_message}");
        }

        self.post_timeout_event()
    }

    fn finish_iteration(
        &mut self,
        exit_kind: ExitKind,
        iteration_count: IterationCount,
        snapshot_restore_mode: SnapshotRestoreMode,
        missing_start_info_message: &str,
    ) -> Result<IterationControl> {
        // A replay has no fuzzer to report to and no statistics: it logs how the testcase
        // ended, then runs the next one from the snapshot or stays stopped after the last.
        if let Some(inputs) = self.replay.as_mut() {
            let input = inputs
                .pop_front()
                .ok_or_else(|| anyhow!("No replayed testcase to finish"))?;
            let last = inputs.is_empty();

            // Set the log level so these messages always print
            if log_level(self.as_conf_object_mut())? < LogLevel::Info as u32 {
                set_log_level(self.as_conf_object_mut(), LogLevel::Info)?;
            }

            info!(
                self.as_conf_object(),
                "Replayed {}: {}",
                input.display(),
                self.last_stop_reason.as_deref().unwrap_or_default()
            );

            if last {
                // The stop handlers save these for a testcase that is followed by another
                if self.save_all_execution_traces {
                    self.save_execution_trace()?;
                }

                if self.symbolic_coverage {
                    self.save_symbolic_coverage()?;
                }

                info!(
                    self.as_conf_object(),
                    "Stopped for repro. {}",
                    Tsffs::repro_restore_hint(&input)
                );

                return Ok(IterationControl::StopRequested);
            }

            self.last_exception_processor_number = None;
            self.last_stop_reason = None;
            self.start_next_execution(true, missing_start_info_message)?;

            return Ok(IterationControl::Continue);
        }

        // 0) Without a start buffer the testcase is handed out by `start_without_buffer`. An
        //    execution that ended before it was called did not run a testcase: the fuzzer's
        //    pending testcase is still to run, so report nothing and wait for the start.
        if self.start_info.get().is_none() && self.no_buffer_testcase.take().is_none() {
            warn!(
                self.as_conf_object(),
                "Execution ended ({}) before start_without_buffer handed out its testcase, not \
                 reporting it. start_without_buffer must be called from a callback the \
                 simulation reaches again after each snapshot restore.",
                self.last_stop_reason.as_deref().unwrap_or_default()
            );
            self.last_exception_processor_number = None;
            self.last_stop_reason = None;
            self.start_next_execution(
                match snapshot_restore_mode {
                    SnapshotRestoreMode::PolicyControlled => {
                        self.should_restore_snapshot_this_iteration()
                    }
                    SnapshotRestoreMode::Always => true,
                },
                missing_start_info_message,
            )?;

            return Ok(IterationControl::Continue);
        }

        // 1) Count this iteration as complete.
        self.iterations += 1;

        // 2) Update outcome counters where this stop reason contributes to stats. This happens
        // before the iteration cap check so the final stats include the last iteration.
        match iteration_count {
            IterationCount::NoCount => {}
            IterationCount::Timeout => {
                self.timeouts += 1;
                self.last_hang_time = Some(SystemTime::now());
            }
            IterationCount::Solution => {
                self.solutions += 1;
                self.last_crash_time = Some(SystemTime::now());
                self.iterations_at_last_crash = self.iterations;
            }
        }

        // 3) Enforce iteration cap before scheduling/resuming work for next iteration.
        if self.iteration_limit != 0 && self.iterations >= self.iteration_limit {
            let duration = SystemTime::now().duration_since(
                *self
                    .start_time
                    .get()
                    .ok_or_else(|| anyhow!("Start time was not set"))?,
            )?;

            // Set the log level so this message always prints
            set_log_level(self.as_conf_object_mut(), LogLevel::Info)?;

            info!(
                self.as_conf_object(),
                "Configured iteration count {} reached. Stopping after {} seconds ({} exec/s).",
                self.iterations,
                duration.as_secs_f32(),
                self.iterations as f32 / duration.as_secs_f32()
            );

            // The fuzzer still has to hear how the final iteration ended, or a solution found
            // on it is never saved. It asks for its next testcase once it is done with that
            // result, so wait for that request before shutting down.
            self.fuzzer_tx
                .get()
                .ok_or_else(|| anyhow!("No fuzzer tx channel"))?
                .send(exit_kind)?;
            if let Some(fuzzer_rx) = self.fuzzer_rx.get_mut() {
                let _ = fuzzer_rx.recv();
            }
            self.log_messages()?;

            self.send_shutdown()?;

            if self.quit_on_iteration_limit {
                quit(0)?;
            } else {
                // Stopping here too: the simulation stays paused rather than resuming into
                // a next iteration, so last_exception_processor_number/last_stop_reason must
                // NOT be cleared below in this case either.
                return Ok(IterationControl::StopRequested);
            }
        }

        // 4) Clear transient per-iteration solution metadata now that we are
        //    committed to setting up and resuming into the next iteration, so a
        //    stale value from this iteration cannot be read during the next one.
        self.last_exception_processor_number = None;
        self.last_stop_reason = None;

        let fuzzer_tx = self
            .fuzzer_tx
            .get()
            .ok_or_else(|| anyhow!("No fuzzer tx channel"))?;

        // 5) Publish this iteration result back to the fuzzer loop.
        fuzzer_tx.send(exit_kind)?;

        // 6) Restore to initial snapshot according to the stop-specific restore policy,
        //    write the next testcase and arm its timeout.
        self.start_next_execution(
            match snapshot_restore_mode {
                SnapshotRestoreMode::PolicyControlled => {
                    self.should_restore_snapshot_this_iteration()
                }
                SnapshotRestoreMode::Always => true,
            },
            missing_start_info_message,
        )?;

        Ok(IterationControl::Continue)
    }

    fn on_simulation_stopped_magic_stop(&mut self) -> Result<()> {
        if !self.have_initial_snapshot() {
            warn!(
                self.as_conf_object(),
                "Stopped normally before start was reached (no snapshot). Resuming without restoring non-existent snapshot."
            );
        } else {
            self.cancel_timeout_event()?;

            // Normal stop path: report successful completion without solution/timeout counters.
            if let IterationControl::StopRequested = self.finish_iteration(
                ExitKind::Ok,
                IterationCount::NoCount,
                SnapshotRestoreMode::PolicyControlled,
                "Missing start buffer or size, not writing testcase.",
            )? {
                return Ok(());
            }
        }

        if self.save_all_execution_traces {
            self.save_execution_trace()?;
        }

        if self.symbolic_coverage {
            self.save_symbolic_coverage()?;
        }

        self.resume()?;

        Ok(())
    }

    fn on_simulation_stopped_with_magic(&mut self, magic_number: MagicNumber) -> Result<()> {
        match magic_number {
            MagicNumber::StartBufferPtrSizePtr
            | MagicNumber::StartBufferPtrSizeVal
            | MagicNumber::StartBufferPtrSizePtrVal => {
                self.on_simulation_stopped_magic_start(magic_number)?
            }
            MagicNumber::StopNormal => self.on_simulation_stopped_magic_stop()?,
            MagicNumber::StopAssert => self.on_simulation_stopped_magic_assert()?,
        }

        Ok(())
    }

    fn on_simulation_stopped_with_manual_start(
        &mut self,
        processor: *mut ConfObject,
        info: ManualStartInfo,
    ) -> Result<()> {
        let first = !self.have_initial_snapshot();

        if first {
            self.add_processor(processor, true)?;

            let start_info = self
                .start_processor()
                .ok_or_else(|| anyhow!("No start processor"))?
                .get_manual_start_info(&info)?;

            self.start_info
                .set(start_info)
                .map_err(|_| anyhow!("Failed to set start info"))?;
            // The fuzzer thread reads the start info (`use_initial_as_corpus`), so it must start
            // after the start info is set
            self.start_fuzzer_thread()?;
            self.start_time
                .set(SystemTime::now())
                .map_err(|_| anyhow!("Failed to set start time"))?;
            self.start_afl_stats()?;
            self.instrument_processors()?;
            self.coverage_enabled = true;
            self.save_initial_snapshot()?;

            // Collect windows coverage info if enabled
            if self.windows && self.symbolic_coverage {
                info!(self.as_conf_object(), "Collecting initial coverage info");
                self.windows_os_info.collect(
                    processor,
                    &self.debuginfo_download_directory,
                    &mut DebugInfoConfig {
                        system: self.symbolic_coverage_system,
                        user_debug_info: &self.debug_info,
                        coverage: &mut self.coverage,
                    },
                    &self.source_file_cache,
                )?;
            }

            self.get_and_write_testcase()?;

            self.post_timeout_event()?;
        }

        self.execution_trace.0.clear();

        self.resume_after_start(first)?;

        Ok(())
    }

    fn on_simulation_stopped_manual_start_without_buffer(
        &mut self,
        processor: *mut ConfObject,
    ) -> Result<()> {
        let first = !self.have_initial_snapshot();

        if first {
            // `start_without_buffer` started the fuzzer thread to get the first testcase
            self.add_processor(processor, true)?;

            self.start_time
                .set(SystemTime::now())
                .map_err(|_| anyhow!("Failed to set start time"))?;
            self.start_afl_stats()?;
            self.instrument_processors()?;
            self.coverage_enabled = true;
            self.save_initial_snapshot()?;

            // Collect windows coverage info if enabled
            if self.windows && self.symbolic_coverage {
                info!(self.as_conf_object(), "Collecting initial coverage info");
                self.windows_os_info.collect(
                    processor,
                    &self.debuginfo_download_directory,
                    &mut DebugInfoConfig {
                        system: self.symbolic_coverage_system,
                        user_debug_info: &self.debug_info,
                        coverage: &mut self.coverage,
                    },
                    &self.source_file_cache,
                )?;
            }

            self.post_timeout_event()?;
        }

        self.execution_trace.0.clear();

        self.resume_after_start(first)?;

        Ok(())
    }

    fn on_simulation_stopped_manual_stop(&mut self) -> Result<()> {
        if !self.have_initial_snapshot() {
            warn!(
                self.as_conf_object(),
                "Stopped for manual stop before start was reached (no snapshot). Resuming without restoring non-existent snapshot."
            );
        } else {
            self.cancel_timeout_event()?;

            // Manual stop behaves like normal completion for accounting purposes.
            if let IterationControl::StopRequested = self.finish_iteration(
                ExitKind::Ok,
                IterationCount::NoCount,
                SnapshotRestoreMode::PolicyControlled,
                "Missing start buffer or size, not writing testcase. This may be due to using manual no-buffer harnessing.",
            )? {
                return Ok(());
            }
        }

        if self.save_all_execution_traces {
            self.save_execution_trace()?;
        }

        if self.symbolic_coverage {
            self.save_symbolic_coverage()?;
        }

        debug!(self.as_conf_object(), "Resuming simulation");

        run_alone(|| {
            continue_simulation(0)?;
            Ok(())
        })?;

        Ok(())
    }

    fn on_simulation_stopped_solution(&mut self, kind: SolutionKind) -> Result<()> {
        if !self.have_initial_snapshot() {
            warn!(
                self.as_conf_object(),
                "Solution {kind:?} before start was reached (no snapshot). Resuming without restoring non-existent snapshot."
            );
        } else {
            self.cancel_timeout_event()?;

            let (exit_kind, iteration_count) = match kind {
                SolutionKind::Timeout => (ExitKind::Timeout, IterationCount::Timeout),
                SolutionKind::Exception { .. }
                | SolutionKind::Breakpoint { .. }
                | SolutionKind::Manual => (ExitKind::Crash, IterationCount::Solution),
            };

            // Solution/timeout path: classify exit kind and increment corresponding counters.
            if let IterationControl::StopRequested = self.finish_iteration(
                exit_kind,
                iteration_count,
                SnapshotRestoreMode::Always,
                "Missing start buffer or size, not writing testcase.",
            )? {
                return Ok(());
            }
        }

        if self.save_all_execution_traces {
            self.save_execution_trace()?;
        }

        if self.symbolic_coverage {
            self.save_symbolic_coverage()?;
        }

        debug!(self.as_conf_object(), "Resuming simulation");

        run_alone(|| {
            continue_simulation(0)?;
            Ok(())
        })?;

        Ok(())
    }

    fn on_simulation_stopped_with_reason(&mut self, reason: StopReason) -> Result<()> {
        debug!(
            self.as_conf_object(),
            "Simulation stopped with reason {reason:?}"
        );

        match reason {
            StopReason::Magic { magic_number } => {
                self.on_simulation_stopped_with_magic(magic_number)
            }
            StopReason::ManualStart { processor, info } => {
                self.on_simulation_stopped_with_manual_start(processor, info)
            }
            StopReason::ManualStartWithoutBuffer { processor } => {
                self.on_simulation_stopped_manual_start_without_buffer(processor)
            }
            StopReason::ManualStop => self.on_simulation_stopped_manual_stop(),
            StopReason::Solution { kind } => self.on_simulation_stopped_solution(kind),
        }
    }

    fn on_simulation_stopped_without_reason(&mut self) -> Result<()> {
        if self.have_initial_snapshot() {
            // We only do anything here if we have run, otherwise the simulation was just
            // stopped for a reason unrelated to fuzzing (like the user using the CLI)
            info!(
                self.as_conf_object(),
                "Simulation stopped without reason, not resuming."
            );

            let duration = SystemTime::now().duration_since(
                *self
                    .start_time
                    .get()
                    .ok_or_else(|| anyhow!("Start time was not set"))?,
            )?;

            // Set the log level so this message always prints
            set_log_level(self.as_conf_object_mut(), LogLevel::Info)?;

            info!(
                self.as_conf_object(),
                "Stopped after {} iterations in {} seconds ({} exec/s).",
                self.iterations,
                duration.as_secs_f32(),
                self.iterations as f32 / duration.as_secs_f32()
            );

            // A replay is not fuzzing: its testcase stays pending with its timeout armed
            if self.shutdown_on_stop_without_reason && self.replay.is_none() {
                // Fuzzing ends here: end the iteration in flight so that the fuzzer thread
                // stops waiting for it
                self.cancel_timeout_event()?;
                self.no_buffer_testcase = None;
                self.fuzzer_tx
                    .get()
                    .ok_or_else(|| anyhow!("No fuzzer tx channel"))?
                    .send(ExitKind::Ok)?;
                self.send_shutdown()?;
            }
            // Otherwise the iteration in flight stays pending and its timeout stays armed: when
            // the simulation is continued it runs to its own stop, which reports its real
            // result. Reporting a result here would attribute every later result to the wrong
            // testcase.
        }

        Ok(())
    }

    /// Called on core simulation stopped HAP
    pub fn on_simulation_stopped(&mut self) -> Result<()> {
        if self.replay.as_ref().is_some_and(|inputs| inputs.is_empty()) {
            // The replay has ended: the simulation is the user's, we do nothing on this
            // HAP, and the reason of this stop must not be taken for a later one
            self.stop_reason = None;

            return Ok(());
        }

        //  Log information from the fuzzer
        self.log_messages()?;
        self.afl_stats_tick(false);

        if let Some(reason) = self.stop_reason.take() {
            self.on_simulation_stopped_with_reason(reason)
        } else {
            self.on_simulation_stopped_without_reason()
        }
    }

    /// Called on core exception HAP. Check to see if this exception is configured as a solution
    /// or all exceptions are solutions and trigger a stop if so
    pub fn on_exception(&mut self, obj: *mut ConfObject, exception: i64) -> Result<()> {
        if self.all_exceptions_are_solutions || self.exceptions.contains(&exception) {
            // Best-effort: failing to resolve the processor number must not prevent this
            // exception from being correctly classified and reported as a solution.
            self.last_exception_processor_number = get_processor_number(obj).ok();
            self.stop_simulation(StopReason::Solution {
                kind: SolutionKind::Exception { number: exception },
            })?;
        }
        Ok(())
    }

    /// Called on breakpoint memory operation HAP. Check to see if this breakpoint is configured
    /// as a solution or if all breakpoints are solutions and trigger a stop if so
    pub fn on_breakpoint_memop(
        &mut self,
        obj: *mut ConfObject,
        breakpoint: i64,
        transaction: *mut GenericTransaction,
    ) -> Result<()> {
        if self.all_breakpoints_are_solutions || self.breakpoints.contains(&(breakpoint as i32)) {
            info!(
                self.as_conf_object(),
                "on_breakpoint_memop({:#x}, {}, {:#x})",
                obj as usize,
                breakpoint,
                transaction as usize
            );

            self.stop_simulation(StopReason::Solution {
                kind: SolutionKind::Breakpoint { number: breakpoint },
            })?;
        }
        Ok(())
    }

    /// Check if magic instructions are set to trigger start and stop conditions, and trigger
    /// them if needed
    pub fn on_magic_instruction(
        &mut self,
        trigger_obj: *mut ConfObject,
        magic_number: MagicNumber,
    ) -> Result<()> {
        trace!(
            self.as_conf_object(),
            "Got magic instruction with magic #{magic_number})"
        );

        if object_is_processor(trigger_obj)? {
            let processor_number = get_processor_number(trigger_obj)?;

            if !self.processors.contains_key(&processor_number) {
                self.add_processor(trigger_obj, false)?;
            }

            let processor = self
                .processors
                .get_mut(&processor_number)
                .ok_or_else(|| anyhow!("Processor not found"))?;

            let index_selector = processor.get_magic_index_selector()?;

            if match magic_number {
                MagicNumber::StartBufferPtrSizePtr
                | MagicNumber::StartBufferPtrSizeVal
                | MagicNumber::StartBufferPtrSizePtrVal => {
                    self.start_on_harness
                        && (if self.magic_start_index == index_selector {
                            // Set this processor as the start processor now that we know it is
                            // enabled, but only set if it is not already set
                            let _ = self.start_processor_number.get_or_init(|| processor_number);
                            true
                        } else {
                            debug!(
                                "Not setting processor {} as start processor",
                                processor_number
                            );
                            false
                        })
                }
                MagicNumber::StopNormal => {
                    self.stop_on_harness && self.magic_stop_indices.contains(&index_selector)
                }
                MagicNumber::StopAssert => {
                    self.stop_on_harness && self.magic_assert_indices.contains(&index_selector)
                }
            } {
                self.stop_simulation(StopReason::Magic { magic_number })?;
            } else {
                debug!(
                    self.as_conf_object(),
                    "Magic instruction {magic_number} was triggered by processor {trigger_obj:?} with index {index_selector} but the index is not configured for this magic number or start/stop on harness was disabled. Configured indices are: start: {}, stop: {:?}, assert: {:?}",
                    self.magic_start_index,
                    self.magic_stop_indices,
                    self.magic_assert_indices
                );
            }
        } else {
            bail!("Magic instruction was triggered by a non-processor object");
        }

        Ok(())
    }

    pub fn on_control_register_write(
        &mut self,
        trigger_obj: *mut ConfObject,
        register_nr: i64,
        value: i64,
    ) -> Result<()> {
        self.on_control_register_write_windows_symcov(trigger_obj, register_nr, value)?;

        Ok(())
    }
}
