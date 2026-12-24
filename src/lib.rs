// Copyright (C) 2024 Intel Corporation
// SPDX-License-Identifier: Apache-2.0

//! TFFS Module for SIMICS
//!
//! # Overview
//!
//! This crate provides a client and module loadable by SIMICS to enable fuzzing on the SIMICS
//! platform. The client is intended to be used by the `simics-fuzz` crate, but it can be used
//! manually to enable additional use cases.
//!
//! # Capabilities
//!
//! The Module can:
//!
//! - Trace branch hits during an execution of a target on an x86_64 processor. These branches
//!   are traced into shared memory in the format understood by the AFL family of tools.
//! - Catch exception/fault events registered in an initial configuration or dynamically using
//!   a SIMICS Python script
//! - Catch timeout events registered in an initial configuration or dynamically using a SIMICS
//!   Python script
//! - Manage the state of a target under test by taking and restoring a snapshot of its state for
//!   deterministic snapshot fuzzing

#![deny(clippy::all)]
// NOTE: We have to do this a lot, and it sucks to have all these functions be unsafe
#![allow(clippy::not_unsafe_ptr_arg_deref)]
#![deny(clippy::unwrap_used)]
#![warn(missing_docs)]

use crate::interfaces::{config::config, fuzz::fuzz};
use crate::state::{SnapshotRestorePolicy, SolutionKind, StopReason};
#[cfg(simics_version = "6")]
use crate::util::Utils;
use anyhow::{anyhow, ensure, Result};
use arch::{Architecture, ArchitectureHint, ArchitectureOperations};
use fuzzer::{messages::FuzzerMessage, ShutdownMessage, Testcase};
use indoc::indoc;
use lcov2::Records;
use libafl::{inputs::HasBytesVec, prelude::ExitKind};
use libafl_bolts::prelude::OwnedMutSlice;
use libafl_targets::AFLppCmpLogMap;
use log::LogMessage;
use magic::MagicNumber;
use num_traits::FromPrimitive as _;
use os::windows::WindowsOsInfo;
use serde::{Deserialize, Serialize};
use serde_json::to_writer;
use simics::continue_simulation;
#[cfg(simics_version = "6")]
use simics::free_attribute;
use simics::{
    break_simulation, class, debug, error, get_class, get_interface, get_processor_number, info,
    lookup_file, object_clock, run_alone, run_command, run_python, simics_init, simics_is_running,
    sys::save_flags_t, trace, version_base, warn, write_configuration_to_file, AsConfObject,
    BreakpointId, ClassCreate, ClassObjectsFinalize, ConfObject, CoreBreakpointMemopHap,
    CoreControlRegisterWriteHap, CoreExceptionHap, CoreMagicInstructionHap,
    CoreSimulationStoppedHap, CpuInstrumentationSubscribeInterface, Event, EventClassFlag,
    FromConfObject, HapHandle, Interface,
};
#[cfg(simics_version = "6")]
use simics::{
    discard_future, restore_micro_checkpoint, save_micro_checkpoint, MicroCheckpointFlags,
};
#[cfg(simics_version = "7")]
// NOTE: save_snapshot used because it is a stable alias for both save_snapshot and take_snapshot
// which is necessary because this module is compatible with base versions which cross the
// deprecation boundary
use simics::{restore_snapshot, save_snapshot};
use source_cov::SourceCache;
use std::{
    alloc::{alloc_zeroed, Layout},
    cell::OnceCell,
    collections::{hash_map::Entry, BTreeSet, HashMap, HashSet, VecDeque},
    ffi::c_void,
    fs::{create_dir_all, remove_dir_all, File},
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    ptr::null_mut,
    str::FromStr,
    sync::mpsc::{Receiver, Sender},
    thread::JoinHandle,
    time::SystemTime,
};
use tracer::{
    tsffs::{on_cached_instruction, on_instruction_after, on_instruction_before},
    ExecutionTrace,
};
use typed_builder::TypedBuilder;
use versions::{Requirement, Versioning};

pub(crate) mod afl_stats;
pub(crate) mod arch;
pub(crate) mod fuzzer;
pub(crate) mod haps;
pub(crate) mod interfaces;
pub(crate) mod log;
pub(crate) mod magic;
pub(crate) mod os;
pub(crate) mod source_cov;
pub(crate) mod state;
pub(crate) mod tracer;
pub(crate) mod traits;
pub(crate) mod util;

/// The class name used for all operations interfacing with SIMICS
pub const CLASS_NAME: &str = env!("CARGO_PKG_NAME");

#[derive(Serialize, Deserialize, Clone, Debug)]
/// An address that was formerly virtual or formerly physical. The actual
/// address *must* be physical.
pub(crate) enum StartPhysicalAddress {
    /// The address was formerly virtual
    WasVirtual(u64),
    /// The address was formerly physical
    WasPhysical(u64),
}

impl StartPhysicalAddress {
    /// Get the physical address
    pub fn physical_address(&self) -> u64 {
        match self {
            StartPhysicalAddress::WasVirtual(addr) => *addr,
            StartPhysicalAddress::WasPhysical(addr) => *addr,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) enum ManualStartAddress {
    Virtual(u64),
    Physical(u64),
}

impl ManualStartAddress {
    pub fn address(&self) -> u64 {
        match self {
            ManualStartAddress::Virtual(addr) => *addr,
            ManualStartAddress::Physical(addr) => *addr,
        }
    }
}

#[derive(TypedBuilder, Serialize, Deserialize, Clone, Debug)]
pub(crate) struct StartInfo {
    /// The physical address of the buffer. Must be physical, if the input address was
    /// virtual, it should be pre-translated
    pub address: StartPhysicalAddress,
    /// The initial contents of the buffer
    pub contents: Vec<u8>,
    /// The initial size of the buffer. This will either be only an address, in which
    /// case the initial size will be `*size_ptr` and the actual size of each testcase
    /// will be written back to `*size_ptr`, a `max_size` in which case the size will
    /// not be written, or a `size_ptr` and `max_size` in which case the size will be
    /// written back to `*size_ptr` and the maximum size will be `max_size`.
    pub size: StartSize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
/// Exactly the same as `StartInfo` except with the semantic difference that the address
/// may not always be stored as physical, the user may provide a virtual address for both
/// the address and the size pointer (if there is one).
pub(crate) struct ManualStartInfo {
    pub address: ManualStartAddress,
    pub size: ManualStartSize,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) enum StartSize {
    SizePtr {
        address: StartPhysicalAddress,
        maximum_size: usize,
    },
    MaxSize(usize),
    SizePtrAndMaxSize {
        address: StartPhysicalAddress,
        maximum_size: usize,
    },
}

impl StartSize {
    pub fn maximum_size(&self) -> usize {
        match self {
            StartSize::SizePtr { maximum_size, .. } => *maximum_size,
            StartSize::MaxSize(maximum_size) => *maximum_size,
            StartSize::SizePtrAndMaxSize { maximum_size, .. } => *maximum_size,
        }
    }

    pub fn physical_address(&self) -> Option<StartPhysicalAddress> {
        match self {
            StartSize::SizePtr { address, .. } => Some(address.clone()),
            StartSize::MaxSize(_) => None,
            StartSize::SizePtrAndMaxSize { address, .. } => Some(address.clone()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(crate) enum ManualStartSize {
    SizePtr {
        address: ManualStartAddress,
    },
    MaxSize(usize),
    SizePtrAndMaxSize {
        address: ManualStartAddress,
        maximum_size: usize,
    },
}

#[class(name = "tsffs", skip_objects_finalize)]
#[derive(AsConfObject, FromConfObject, Default)]
/// The main module class for the TSFFS fuzzer, stores state and configuration information
pub(crate) struct Tsffs {
    #[class(attribute(optional, default = false))]
    /// Whether all breakpoints are treated as solutions. When set to `True`, any breakpoint
    /// which triggers a `Core_Breakpoint_Memop` HAP will be treated as a solution. This allows
    /// setting memory breakpoints on specific memory locations to trigger a solution when the
    /// memory is read, written, or executed. Not all breakpoints cause this HAP to occur.
    ///
    /// For example, to set an execution breakpoint on the address $addr:
    ///
    /// $addr = 0x100000
    /// $bp = (bp.memory.break -x $addr)
    /// @tsffs.all_breakpoints_are_solutions = True
    ///
    /// Tsffs will treat the breakpoint as a solution (along with all other
    /// breakpoints), and the fuzzer will stop when the breakpoint is hit.
    pub all_breakpoints_are_solutions: bool,
    #[class(attribute(optional, default = false))]
    /// Whether all exceptions are treated as solutions. When set to `True`, any CPU exception
    /// or interrupt which triggers a `Core_Exception` HAP will be treated as a solution. This
    /// can be useful when enabled in a callback after which any exception is considered a
    /// solution and is typically not useful when enabled during the start-up process because
    /// most processors will generate exceptions during start-up and during normal operation.
    pub all_exceptions_are_solutions: bool,
    #[class(attribute(optional))]
    /// The set of exceptions which are treated as solutions. For example on x86_64, setting:
    ///
    /// @tsffs.exceptions = [14]
    ///
    /// would treat any page fault as a solution.
    pub exceptions: BTreeSet<i64>,
    #[class(attribute(optional))]
    /// The set of breakpoints which are treated as solutions. For example, to set a solution
    /// breakpoint on the address $addr (note the breakpoint set from the Simics command is
    /// accessed through the simenv namespace):
    ///
    /// $addr = 0x100000
    /// $bp = (bp.memory.break -x $addr)
    /// @tsffs.breakpoints = [simenv.bp]
    pub breakpoints: BTreeSet<BreakpointId>,
    #[class(attribute(optional, default = 5.0))]
    /// The timeout in seconds of virtual time for each iteration of the fuzzer. If the virtual
    /// time timeout is exceeded for a single iteration, the iteration is stopped and the testcase
    /// is saved as a solution.
    pub timeout: f64,
    #[class(attribute(optional, default = SnapshotRestorePolicy::Always))]
    /// Snapshot restore policy for normal iteration boundaries.
    ///
    /// Accepted values:
    /// - `1` restores on every normal iteration (default)
    /// - `N > 1` restores every N iterations based on the global iteration count
    /// - `0` disables restores after startup
    ///
    /// Solution iterations always restore the initial snapshot before resuming if one exists.
    pub snapshot_restore_interval: SnapshotRestorePolicy,
    #[class(attribute(optional, default = true))]
    /// Whether the fuzzer should start on compiled-in harnesses. If set to `True`, the fuzzer
    /// will start fuzzing when a harness macro is executed.
    pub start_on_harness: bool,
    #[class(attribute(optional, default = true))]
    /// Whether the fuzzer should stop on compiled-in harnesses. If set to `True`, the fuzzer
    /// will start fuzzing when a harness macro is executed.
    pub stop_on_harness: bool,
    #[class(attribute(optional, default = true))]
    /// Whether TSFFS resumes the simulation by itself once the first testcase of a `repro`
    /// call is prepared.
    ///
    /// When set to `False`, TSFFS prepares that testcase (snapshot, testcase write, timeout
    /// event) and leaves the simulation stopped at the harness start. This is useful when
    /// an external debugger (for example a GDB stub) should control resume, or to start a
    /// tool such as `collect-coverage` there. The testcases after the first one of a
    /// directory always run without a stop in between.
    pub repro_auto_continue: bool,
    #[class(attribute(optional, default = 0))]
    /// The index number which is passed to the platform-specific magic instruction HAP
    /// by a compiled-in harness to signal that the fuzzer should start the fuzzing loop.
    ///
    /// This option is useful when fuzzing a target which has multiple start harnesses compiled
    /// into it, and the fuzzer should start on a specific harness.
    ///
    /// There can only be one magic start value, because only one fuzzing loop can be running
    /// (and they cannot be nested). This only has an effect if `start_on_harness` is set.
    pub magic_start_index: u64,
    #[class(attribute(optional, default = vec![0]))]
    /// The magic numbers which is passed to the platform-specific magic instruction HAP
    /// by a compiled-in harness to signal that the fuzzer should stop execution of the current
    /// iteration.
    ///
    /// This option is useful when fuzzing a target which has multiple stop harnesses compiled
    /// into it, and the fuzzer should stop on a specific subset of stop harness macro calls.
    ///
    /// This only has an effect if `stop_on_harness` is set.
    pub magic_stop_indices: Vec<u64>,
    #[class(attribute(optional, default = vec![0]))]
    /// The numbers which are passed to the platform-specific magic instruction HAP by a
    /// compiled-in harness to signal that the fuzzer should stop execution of the
    /// current iteration and save the testcase as a solution.
    ///
    /// This only has an effect if `stop_on_harness` is set.
    pub magic_assert_indices: Vec<u64>,
    #[class(attribute(optional))]
    /// The limit on the number of fuzzing iterations to execute. If set to 0, the fuzzer will
    /// run indefinitely. If set to a positive integer, the fuzzer will run until the limit is
    /// reached.
    pub iteration_limit: usize,
    #[class(attribute(optional, default = 8))]
    /// The size of the corpus to generate randomly. If `generate_random_corpus` is set to
    /// `True`, the fuzzer will generate a random corpus of this size before starting the
    /// fuzzing loop.
    pub initial_random_corpus_size: usize,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("corpus")))]
    /// The directory to load the corpus from and save new corpus items to. This directory
    /// may be a SIMICS relative path prefixed with "%simics%". It is an error to provide no
    /// corpus directory when `set_generate_random_corpus(True)` has not been called prior to
    /// fuzzer startup. It is also an error to provide an *empty* corpus directory without
    /// calling `set_generate_random_corpus(True)`.  If not provided, "%simics%/corpus" will
    /// be used by default.
    pub corpus_directory: PathBuf,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("solutions")))]
    /// The directory to save solutions to. This directory may be a SIMICS relative path
    /// prefixed with "%simics%". If not provided, "%simics%/solutions" will be used by
    /// default.
    pub solutions_directory: PathBuf,
    #[class(attribute(optional, default = false))]
    /// Whether to generate a random corpus before starting the fuzzing loop. If set to `True`,
    /// the fuzzer will generate a random corpus of size `initial_random_corpus_size` before
    /// starting the fuzzing loop. This should generally be used only for debugging and testing
    /// purposes, and is not recommended for use in production. A real corpus representative of
    /// both valid and invalid inputs should be used in production.
    pub generate_random_corpus: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to use selective instrumentation on x86-64 and i386 processors. When enabled,
    /// each instruction is classified once when Simics adds it to its instruction cache, and
    /// callbacks are attached only to branches and (with `cmplog`) comparisons, instead of
    /// running a callback on every executed instruction. Feedback is unchanged. Execution
    /// trace saving and symbolic coverage still use per-instruction callbacks. Must be set
    /// before fuzzing starts.
    pub selective_instrumentation: bool,
    #[class(attribute(optional, default = true))]
    /// Whether comparison logging should be used during fuzzing to enable value-driven
    /// mutations. If set to `True`, the fuzzer will use comparison logging to enable
    /// value-driven mutations. This should always be enabled unless the target is known to
    /// not benefit from value-driven mutations or run too slowly when solving for comparison
    /// values.
    pub cmplog: bool,
    #[class(attribute(optional, default = true))]
    /// Whether coverage reporting should be enabled. When enabled, new edge addresses will
    /// be logged.
    pub coverage_reporting: bool,
    #[class(attribute(optional))]
    /// A set of executable files to tokenize. Tokens will be extracted from these files and
    /// used to drive token mutations of testcases.
    pub token_executables: Vec<PathBuf>,
    #[class(attribute(optional))]
    /// A set of source files to tokenize. Tokens will be extracted from these files and used
    /// to drive token mutations of testcases. C source files are expected, and strings and
    /// tokens will be extracted from strings in the source files.
    pub token_src_files: Vec<PathBuf>,
    #[class(attribute(optional))]
    /// Files in the format of:
    ///
    /// x = "hello"
    /// y = "foo\x41bar"
    ///
    /// which will be used to drive token mutations of testcases.
    pub token_files: Vec<PathBuf>,
    #[class(attribute(optional))]
    /// Sets of tokens to use to drive token mutations of testcases. Each token set is a
    /// bytes which will be randomically inserted into testcases.
    pub tokens: Vec<Vec<u8>>,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("checkpoint.ckpt")))]
    /// The path to the checkpoint saved prior to fuzzing when using snapshots
    pub checkpoint_path: PathBuf,
    #[class(attribute(optional, default = true))]
    pub pre_snapshot_checkpoint: bool,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("log.json")))]
    /// The path to the log file which will be used to log the fuzzer's output statistics
    pub log_path: PathBuf,
    #[class(attribute(optional, default = true))]
    pub log_to_file: bool,
    #[class(attribute(optional, default = false))]
    pub keep_all_corpus: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to use the initial contents of the testcase buffer as an entry in the corpus
    pub use_initial_as_corpus: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to enable extra debug logging for LibAFL
    pub debug_log_libafl: bool,
    #[class(attribute(optional, default = true))]
    /// Whether to send shut down on stops without reason. This means fuzzing cannot be resumed.
    pub shutdown_on_stop_without_reason: bool,
    #[class(attribute(optional, default = true))]
    /// Whether to quit on iteration limit
    pub quit_on_iteration_limit: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to save execution traces of test cases which result in a timeout
    pub save_timeout_execution_traces: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to save execution traces of test cases which result in a solution
    pub save_solution_execution_traces: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to save execution traces of test cases which result in an interesting input
    pub save_interesting_execution_traces: bool,
    #[class(attribute(optional, default = false))]
    /// Whether to save all execution traces. This will consume a very large amount of resources
    /// and should only be used for debugging and testing purposes.
    pub save_all_execution_traces: bool,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("execution-traces")))]
    /// The directory to save execution traces to, if any are set to be saved. This
    /// directory may be a SIMICS relative path prefixed with "%simics%". If not
    /// provided, "%simics%/execution-traces" will be used by default.
    pub execution_trace_directory: PathBuf,
    #[class(attribute(optional, default = false))]
    /// Whether execution traces should include just PC (vs instruction text and bytes)
    pub execution_trace_pc_only: bool,
    #[class(attribute(optional, default = true))]
    /// Whether a heartbeat message should be emitted every `heartbeat_interval` seconds
    pub heartbeat: bool,
    #[class(attribute(optional, default = 60))]
    /// The interval in seconds between heartbeat messages
    pub heartbeat_interval: u64,
    #[class(attribute(optional, default = true))]
    /// Whether AFL++-compatible statistics (`fuzzer_stats`) are maintained in the Instance
    /// directory `<output_directory>/<instance_name>/` while fuzzing.
    pub afl_stats: bool,
    #[class(attribute(optional, default = 10))]
    /// The wall-clock interval in seconds between AFL statistics writes. The interval is
    /// checked each time the simulation stops, so a long iteration delays the next write.
    pub afl_stats_interval: u64,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("output")))]
    /// The directory containing one Instance directory per fuzzing session. If not provided,
    /// "%simics%/output" will be used by default.
    pub output_directory: PathBuf,
    #[class(attribute(optional, default = "default".to_string()))]
    /// The name of this session's Instance directory under `output_directory`. It may contain
    /// only letters, digits, '.', '_' and '-', and may not consist only of dots.
    pub instance_name: String,

    #[class(attribute(optional, default = false))]
    /// Whether symbolic coverage should be used during fuzzing
    pub symbolic_coverage: bool,
    #[class(attribute(optional, default = false))]
    /// Whether windows is being run in the simulation
    pub windows: bool,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("debuginfo-cache")))]
    /// Directory in which to download PDB and EXE files from symbol servers on Windows
    pub debuginfo_download_directory: PathBuf,
    #[class(attribute(optional))]
    /// Mapping of file name (name and extension e.g. fuzzer-app.exe or target.sys)
    /// to a tuple of (exe path, debuginfo path) where debuginfo is either a PDB or DWARF
    /// file
    pub debug_info: HashMap<String, Vec<PathBuf>>,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("debuginfo-source")))]
    /// Directory in which source files are located. Source files do not need to be arranged in
    /// the same directory structure as the compiled source, and are looked up by hash.
    pub debuginfo_source_directory: PathBuf,
    #[class(attribute(optional, default = false))]
    /// Whether symbolic coverage should be collected for system components by downloading
    /// executable and debug info files where possible.
    pub symbolic_coverage_system: bool,
    #[class(attribute(optional, default = lookup_file("%simics%")?.join("symbolic-coverage")))]
    /// Directory in which source files are located. Source files do not need to be arranged in
    /// the same directory structure as the compiled source, and are looked up by hash.
    pub symbolic_coverage_directory: PathBuf,

    #[class(attribute(pseudo))]
    /// The processor number of the processor which raised the most recently detected
    /// exception-based solution. `Nil` if no exception-based solution has been detected
    /// since the start of the current iteration.
    ///
    /// This attribute is informational and transient: it reflects internal fuzzer state,
    /// is cleared at the start of each iteration (in repro mode, each time `repro`
    /// prepares another testcase), and is not saved across checkpoints.
    /// Setting it has no effect on fuzzing behavior; it will be overwritten at the next
    /// exception-based solution or clear point.
    pub last_exception_processor_number: Option<i32>,
    #[class(attribute(pseudo))]
    /// The reason the simulation most recently stopped, in the same serialized form
    /// used internally by the fuzzer. `Nil` if the simulation has not stopped since the
    /// start of the current iteration.
    ///
    /// This attribute is informational and transient: it reflects internal fuzzer state,
    /// is cleared at the start of each iteration (in repro mode, each time `repro`
    /// prepares another testcase), and is not saved across checkpoints.
    /// Setting it has no effect on fuzzing behavior; it will be overwritten at the next
    /// exception-based solution or clear point.
    pub last_stop_reason: Option<String>,

    /// Handle for the core simulation stopped hap
    stop_hap_handle: HapHandle,
    /// Handle for the core breakpoint memop hap
    breakpoint_memop_hap_handle: HapHandle,
    /// Handle for exception HAP
    exception_hap_handle: HapHandle,
    /// The handle for the registered magic HAP, used to
    /// listen for magic start and stop if `start_on_harness`
    /// or `stop_on_harness` are set.
    magic_hap_handle: HapHandle,
    /// Handle for the core control register write hap
    control_register_write_hap_handle: HapHandle,

    /// A mapping of architecture hints from CPU index to architecture hint. This architecture
    /// hint overrides the detected architecture of the CPU core. This is useful when the
    /// architecture of the CPU core is not detected correctly, or when the architecture of the
    /// CPU core is not known at the time the fuzzer is started. Specifically, x86 cores which
    /// report their architecture as x86_64 can be overridden to x86.
    pub architecture_hints: HashMap<i32, ArchitectureHint>,
    // Threads and message channels
    /// Fuzzer thread
    fuzz_thread: OnceCell<JoinHandle<Result<()>>>,
    /// Message sender to the fuzzer thread. TSFFS sends exit kinds to the fuzzer thread to
    /// report whether testcases resulted in normal exit, timeout, or solutions.
    fuzzer_tx: OnceCell<Sender<ExitKind>>,
    /// Message receiver from the fuzzer thread. TSFFS receives new testcases and run configuration
    /// from the fuzzer thread.
    fuzzer_rx: OnceCell<Receiver<Testcase>>,
    /// A message sender to inform the fuzzer thread that it should exit.
    fuzzer_shutdown: OnceCell<Sender<ShutdownMessage>>,
    /// Reciever from the fuzzer thread to receive messages from the fuzzer thread
    /// including status messages and structured introspection data like new edge findings.
    fuzzer_messages: OnceCell<Receiver<FuzzerMessage>>,

    // Fuzzer coverage maps
    /// The coverage map
    coverage_map: OnceCell<OwnedMutSlice<'static, u8>>,
    /// A pointer to the AFL++ comparison map
    aflpp_cmp_map_ptr: OnceCell<*mut AFLppCmpLogMap>,
    /// The owned AFL++ comparison map
    aflpp_cmp_map: OnceCell<&'static mut AFLppCmpLogMap>,
    /// The previous location for coverage for calculating the hash of edges.
    coverage_prev_loc: u64,
    /// The registered timeout event which is registered and used to detect timeouts in
    /// virtual time
    timeout_event: OnceCell<Event>,
    /// The set of edges which have been seen at least once.
    edges_seen: HashSet<u64>,
    /// A map of the new edges to their AFL indices seen since the last time the fuzzer
    /// provided an update. This is not cleared every execution.
    edges_seen_since_last: HashMap<u64, u64>,
    /// The set of PCs comprising the current execution trace. This is cleared every execution.
    execution_trace: ExecutionTrace,
    /// The current line coverage state comprising the total execution. This is not
    /// cleared and is persistent across the full campaign until the fuzzer stops.
    coverage: Records,

    /// The name of the fuzz snapshot, if saved
    snapshot_name: OnceCell<String>,
    /// The index of the micro checkpoint saved for the fuzzer. Only present if not using
    /// snapshots.
    micro_checkpoint_index: OnceCell<i32>,

    /// The reason the current stop occurred
    stop_reason: Option<StopReason>,
    /// The buffer and size information, if saved
    start_info: OnceCell<StartInfo>,

    // #[builder(default = SystemTime::now())]
    /// The time the fuzzer was started at
    start_time: OnceCell<SystemTime>,
    // #[builder(default = SystemTime::now())]
    /// The time the fuzzer was started at
    last_heartbeat_time: Option<SystemTime>,

    log: OnceCell<File>,

    /// The writer for this session's AFL Instance, once the session has started
    afl_writer: Option<afl_stats::InstanceWriter>,
    /// When AFL statistics were last written
    last_afl_stats_time: Option<SystemTime>,
    /// When the last interesting input was found
    last_find_time: Option<SystemTime>,
    /// When the last crash happened
    last_crash_time: Option<SystemTime>,
    /// When the last timeout happened
    last_hang_time: Option<SystemTime>,
    /// The iteration count at the last crash
    iterations_at_last_crash: usize,
    /// The latest counts published by the fuzzer thread's `TsffsAflStatsStage`
    afl_snapshot: afl_stats::snapshot::SharedSnapshot,
    /// The generation of the newest snapshot taken from `afl_snapshot`
    afl_snapshot_generation: u64,
    /// The newest snapshot taken from `afl_snapshot`
    afl_fuzzer_snapshot: Option<afl_stats::snapshot::FuzzerSnapshot>,
    /// Live corpus size: bumped for each `Interesting` message, overwritten by snapshots
    afl_corpus_count: u64,
    /// Live Edge count: bumped by the Edges each `Interesting` message adds, overwritten by
    /// snapshots
    afl_edges_found: u64,

    /// Whether cmplog is currently enabled
    coverage_enabled: bool,
    /// Whether cmplog is currently enabled
    cmplog_enabled: bool,
    /// The number of the processor which starts the fuzzing loop (via magic or manual methods)
    start_processor_number: OnceCell<i32>,
    /// Tracked processors. This always includes the start processor, and may include
    /// additional processors that are manually added by the user
    processors: HashMap<i32, Architecture>,
    /// Tracked processors whose feedback callbacks have been subscribed
    instrumented_processors: HashSet<i32>,
    /// Whether a cached-instruction callback failure has already been reported
    cached_feedback_error_reported: bool,
    /// The files of the testcases `repro` still has to run. The first one is the testcase
    /// being executed. `None` while fuzzing, and empty once the last one has ended: the
    /// simulation then stays stopped and stops are not handled.
    replay: Option<VecDeque<PathBuf>>,
    /// The testcase `start_without_buffer` handed out whose result the fuzzer has not been
    /// told yet. TSFFS cannot see where a testcase goes without a buffer: an execution that
    /// ends without one handed out did not run a testcase and is not reported.
    no_buffer_testcase: Option<Vec<u8>>,
    /// Whether the `start` bookmark of repro mode is set (Simics 6 only)
    repro_bookmark_set: bool,
    /// The number of iterations which have been executed so far
    iterations: usize,
    /// Whether snapshots are used. Snapshots are used on Simics 7.0.0 and later.
    use_snapshots: bool,
    /// The number of timeouts so far
    timeouts: usize,
    /// The number of solutions so far
    solutions: usize,

    windows_os_info: WindowsOsInfo,
    cr3_cache: HashMap<i32, i64>,
    source_file_cache: SourceCache,
}

impl ClassObjectsFinalize for Tsffs {
    unsafe fn objects_finalized(instance: *mut ConfObject) -> simics::Result<()> {
        let tsffs: &'static mut Tsffs = instance.into();
        tsffs.stop_hap_handle = CoreSimulationStoppedHap::add_callback(
            // NOTE: Core_Simulation_Stopped is called with an object, exception and
            // error string, but the exception is always
            // SimException::SimExc_No_Exception and the error string is always
            // null_mut.
            move |_, _, _| {
                // On stops, call the module's stop callback method, which will in turn call the
                // stop callback methods on each of the module's components. The stop reason will
                // be retrieved from the module, if one is set. It is an error for the module to
                // stop itself without setting a reason
                let tsffs: &'static mut Tsffs = instance.into();
                tsffs
                    .on_simulation_stopped()
                    .expect("Error calling simulation stopped callback");
            },
        )?;
        tsffs.breakpoint_memop_hap_handle =
            CoreBreakpointMemopHap::add_callback(move |trigger_obj, breakpoint_number, memop| {
                let tsffs: &'static mut Tsffs = instance.into();
                tsffs
                    .on_breakpoint_memop(trigger_obj, breakpoint_number, memop)
                    .expect("Error calling breakpoint memop callback");
            })?;
        tsffs.exception_hap_handle =
            CoreExceptionHap::add_callback(move |trigger_obj, exception_number| {
                let tsffs: &'static mut Tsffs = instance.into();
                tsffs
                    .on_exception(trigger_obj, exception_number)
                    .expect("Error calling breakpoint memop callback");
            })?;
        tsffs.magic_hap_handle =
            CoreMagicInstructionHap::add_callback(move |trigger_obj, magic_number| {
                let tsffs: &'static mut Tsffs = instance.into();

                // NOTE: Some things (notably, the x86_64 UEFI app loader) do a
                // legitimate CPUID (in the UEFI loader, with number 0xc aka
                // eax=0xc4711) that registers as a magic number. We therefore permit
                // non-valid magic numbers to be executed, but we do nothing for them.
                //
                // Platforms which encode TSFFS magic numbers differently map them to a
                // `MagicNumber` in `Architecture::platform_magic_number`.
                if let Some(magic_number) = MagicNumber::from_i64(magic_number)
                    .or_else(|| Architecture::platform_magic_number(trigger_obj, magic_number))
                {
                    tsffs
                        .on_magic_instruction(trigger_obj, magic_number)
                        .expect("Failed to execute on_magic_instruction callback")
                }
            })?;
        tsffs.control_register_write_hap_handle =
            CoreControlRegisterWriteHap::add_callback(move |trigger_obj, register_nr, value| {
                let tsffs: &'static mut Tsffs = instance.into();
                tsffs
                    .on_control_register_write(trigger_obj, register_nr, value)
                    .expect("Failed to execute on_control_register_write callback")
            })?;
        tsffs
            .coverage_map
            .set(OwnedMutSlice::from(vec![0; Tsffs::COVERAGE_MAP_SIZE]))
            .map_err(|_e| anyhow!("Value already set"))?;

        tsffs
            .aflpp_cmp_map_ptr
            .set(unsafe { alloc_zeroed(Layout::new::<AFLppCmpLogMap>()) as *mut _ })
            .map_err(|_e| anyhow!("Value already set"))?;

        tsffs
            .aflpp_cmp_map
            .set(unsafe {
                &mut **tsffs
                    .aflpp_cmp_map_ptr
                    .get()
                    .expect("Value just set and known to be valid")
            })
            .map_err(|_e| anyhow!("Value already set"))?;

        tsffs
            .timeout_event
            .set(
                Event::builder()
                    .name(Tsffs::TIMEOUT_EVENT_NAME)
                    .cls(get_class(CLASS_NAME).expect("Error getting class"))
                    .flags(EventClassFlag::Sim_EC_No_Flags)
                    .build(),
            )
            .map_err(|_e| anyhow!("Value already set"))?;

        // Check whether snapshots should be used. This is a runtime check because the module
        // may be loaded in either Simics 6 or Simics 7.
        let version = version_base()
            .map_err(|e| anyhow!("Error getting version string: {}", e))
            .and_then(|v| {
                v.split(' ')
                    .next_back()
                    .ok_or_else(|| anyhow!("Error parsing version string '{}'", v))
                    .map(|s| s.to_string())
            })
            .and_then(|v| {
                Versioning::from_str(&v).map_err(|e| anyhow!("Error parsing version string: {e}"))
            })?;

        tsffs.use_snapshots = Requirement::from_str(">=7.0.0")
            .map_err(|e| anyhow!("Error parsing requirement: {}", e))?
            .matches(&version);

        Ok(())
    }
}

impl Tsffs {
    /// The size of the coverage map in bytes
    pub const COVERAGE_MAP_SIZE: usize = 128 * 1024;
    /// The name of the registered timeout event
    pub const TIMEOUT_EVENT_NAME: &'static str = "detector_timeout_event";
    /// The name of the initial snapshot
    pub const SNAPSHOT_NAME: &'static str = "tsffs-origin-snapshot";
}

impl Tsffs {
    /// How the user goes back to the harness with `testcase` written, shown when stopped
    /// for repro. Simics 6 has a bookmark there. The Simics 7 snapshot is taken before the
    /// testcase is written, so `repro` itself is the way back.
    #[cfg_attr(simics_version = "6", allow(unused_variables))]
    pub fn repro_restore_hint(testcase: &Path) -> String {
        #[cfg(simics_version = "6")]
        return "Restore origin state with 'reverse-to start'".to_string();
        #[cfg(simics_version = "7")]
        // Simics logs the message as a printf format: a literal `%` must be doubled
        return format!(
            "Run the testcase again from the harness with '@tsffs.iface.fuzz.repro({:?})'",
            testcase.display().to_string()
        )
        .replace('%', "%%");
    }
}

/// Implementations for controlling the simulation
impl Tsffs {
    /// Stop the simulation with a reason
    pub fn stop_simulation(&mut self, reason: StopReason) -> Result<()> {
        let break_string = reason.to_string();

        // Simics drops a break requested while the simulation is stopped (from the CLI or a
        // Core_Simulation_Stopped callback): the request would be taken for the next stop,
        // whatever stops it, and a testcase asked for meanwhile would never come.
        ensure!(
            simics_is_running()?,
            "{break_string} was requested while the simulation is stopped. Call the start, \
             stop and solution methods from a callback that runs during the simulation: a \
             magic instruction hap, a Core_Breakpoint_Memop hap, or a script-branch"
        );

        self.last_stop_reason = Some(break_string.clone());
        self.stop_reason = Some(reason);

        break_simulation(break_string)?;

        Ok(())
    }
}

/// Implementations for common functionality
impl Tsffs {
    /// Add a monitored processor to the simulation and whether the processor is the
    /// "start processor" which is the processor running when the fuzzing loop begins
    pub fn add_processor(&mut self, cpu: *mut ConfObject, is_start: bool) -> Result<()> {
        let cpu_number = get_processor_number(cpu)?;
        debug!(
            self.as_conf_object(),
            "Adding {}processor {} to fuzzer",
            if is_start { "start " } else { "" },
            cpu_number
        );

        if let Entry::Vacant(e) = self.processors.entry(cpu_number) {
            e.insert(
                if let Some(hint) = self.architecture_hints.get(&cpu_number) {
                    hint.architecture(cpu)?
                } else {
                    Architecture::new(cpu)?
                },
            );
        }

        // Processors added before fuzzing starts are instrumented when coverage is enabled,
        // so the mode reflects the final configuration. All feedback is gated on
        // coverage_enabled, so deferring the subscription is not observable.
        if self.coverage_enabled {
            self.instrument_processors()?;
        }

        if is_start {
            self.start_processor_number
                .set(cpu_number)
                .map_err(|_| anyhow!("Start processor number already set"))?;
        }

        Ok(())
    }

    /// Whether any execution-trace saving option is enabled.
    pub(crate) fn saves_execution_traces(&self) -> bool {
        self.save_all_execution_traces
            || self.save_interesting_execution_traces
            || self.save_solution_execution_traces
            || self.save_timeout_execution_traces
    }

    /// Enabled features that need callbacks on every instruction.
    fn full_instruction_features(&self) -> Vec<&'static str> {
        [
            ("symbolic/source coverage", self.symbolic_coverage),
            ("all execution traces", self.save_all_execution_traces),
            (
                "interesting execution traces",
                self.save_interesting_execution_traces,
            ),
            (
                "solution execution traces",
                self.save_solution_execution_traces,
            ),
            (
                "timeout execution traces",
                self.save_timeout_execution_traces,
            ),
        ]
        .into_iter()
        .filter_map(|(name, enabled)| enabled.then_some(name))
        .collect()
    }

    /// Subscribe feedback callbacks on every tracked processor not yet instrumented. Called
    /// when fuzzing starts (and for processors added afterwards). When
    /// `selective_instrumentation` is enabled, x86-64 and i386 processors use cached-instruction
    /// instrumentation unless a full-instruction feature is enabled or the CPU model lacks the
    /// cached-instruction API; otherwise every processor uses per-instruction callbacks.
    pub(crate) fn instrument_processors(&mut self) -> Result<()> {
        let features = self.full_instruction_features();
        let tsffs = self as *mut Self as *mut c_void;
        let mut pending = self
            .processors
            .keys()
            .filter(|n| !self.instrumented_processors.contains(n))
            .copied()
            .collect::<Vec<_>>();
        pending.sort();

        for cpu_number in pending {
            let Some(architecture) = self.processors.get_mut(&cpu_number) else {
                continue;
            };
            let cpu = architecture.cpu();
            // Err(Some(reason)) falls back to full-instruction mode with a warning; Err(None)
            // is the default (selective mode not requested) and stays silent.
            let mut selective: Result<(), Option<String>> = if !self.selective_instrumentation {
                Err(None)
            } else if !features.is_empty() {
                Err(Some(format!(
                    "full-instruction instrumentation enabled for {}; callbacks on every instruction may substantially reduce fuzzing throughput",
                    features.join(", ")
                )))
            } else {
                architecture
                    .enable_cached_instrumentation(self.cmplog)
                    .map_err(|error| {
                        Some(format!(
                            "selective instrumentation unavailable ({error:#}); using full-instruction instrumentation"
                        ))
                    })
            };
            let mut cpu_interface: CpuInstrumentationSubscribeInterface = get_interface(cpu)?;
            if selective.is_ok() {
                selective = cpu_interface
                    .register_cached_instruction_cb(null_mut(), Some(on_cached_instruction), tsffs)
                    .map(|_| ())
                    .map_err(|error| {
                        Some(format!(
                            "failed to subscribe to cached instructions ({error}); using full-instruction instrumentation"
                        ))
                    });
            }

            match selective {
                Ok(()) => info!(
                    self.as_conf_object(),
                    "CPU {cpu_number}: selective branch/compare instrumentation enabled"
                ),
                Err(reason) => {
                    if let Some(reason) = reason {
                        warn!(self.as_conf_object(), "CPU {cpu_number}: {reason}");
                    }
                    cpu_interface.register_instruction_after_cb(
                        null_mut(),
                        Some(on_instruction_after),
                        tsffs,
                    )?;
                    cpu_interface.register_instruction_before_cb(
                        null_mut(),
                        Some(on_instruction_before),
                        tsffs,
                    )?;
                }
            }
            self.instrumented_processors.insert(cpu_number);
        }

        Ok(())
    }

    /// Return a reference to the saved "start processor" if there is one. There will be no
    /// "start processor" before a start harness (manual or magic) is executed.
    pub fn start_processor(&mut self) -> Option<&mut Architecture> {
        self.start_processor_number
            .get()
            .and_then(|n| self.processors.get_mut(n))
    }
}

impl Tsffs {
    /// Save the initial snapshot using the configured method (either rev-exec micro checkpoints
    /// or snapshots)
    pub fn save_initial_snapshot(&mut self) -> Result<()> {
        if self.have_initial_snapshot() {
            return Ok(());
        }

        // Disable VMP if it is enabled
        info!(self.as_conf_object(), "Disabling VMP");
        if let Err(e) = run_command("disable-vmp") {
            warn!(self.as_conf_object(), "Failed to disable VMP: {}", e);
        }

        // Initialize the source cache for source/line lookups
        info!(self.as_conf_object(), "Initializing source cache");
        self.source_file_cache = SourceCache::new(&self.debuginfo_source_directory)?;

        self.log(LogMessage::startup())?;

        #[cfg(simics_version = "7")]
        {
            if self.pre_snapshot_checkpoint {
                debug!(
                    self.as_conf_object(),
                    "Saving checkpoint to {}",
                    self.checkpoint_path.display()
                );

                if self.checkpoint_path.exists() {
                    remove_dir_all(&self.checkpoint_path)?;
                }

                write_configuration_to_file(&self.checkpoint_path, save_flags_t(0))?;
            }

            debug!(self.as_conf_object(), "Saving initial snapshot");

            save_snapshot(Self::SNAPSHOT_NAME)?;
            self.snapshot_name
                .set(Self::SNAPSHOT_NAME.to_string())
                .map_err(|_| anyhow!("Snapshot name already set"))?;
        }

        #[cfg(simics_version = "6")]
        {
            if self.pre_snapshot_checkpoint {
                debug!(
                    self.as_conf_object(),
                    "Saving checkpoint to {}",
                    self.checkpoint_path.display()
                );

                if self.checkpoint_path.exists() {
                    remove_dir_all(&self.checkpoint_path)?;
                }

                write_configuration_to_file(&self.checkpoint_path, save_flags_t(0))?;
            }

            debug!(self.as_conf_object(), "Saving initial micro checkpoint");

            save_micro_checkpoint(
                Self::SNAPSHOT_NAME,
                MicroCheckpointFlags::Sim_MC_ID_User | MicroCheckpointFlags::Sim_MC_Persistent,
            )?;

            self.snapshot_name
                .set(Self::SNAPSHOT_NAME.to_string())
                .map_err(|_| anyhow!("Snapshot name already set"))?;

            self.micro_checkpoint_index
                .set(
                    Utils::get_micro_checkpoints()?
                        .iter()
                        .enumerate()
                        .find_map(|(i, c)| (c.name == Self::SNAPSHOT_NAME).then_some(i as i32))
                        .ok_or_else(|| {
                            anyhow!("No micro checkpoint with just-registered name found")
                        })?,
                )
                .map_err(|_| anyhow!("Micro checkpoint index already set"))?;
        }

        Ok(())
    }

    /// Restore the initial snapshot using the configured method (either rev-exec micro checkpoints
    /// or snapshots)
    pub fn restore_initial_snapshot(&mut self) -> Result<()> {
        #[cfg(simics_version = "7")]
        restore_snapshot(Self::SNAPSHOT_NAME)?;
        #[cfg(simics_version = "6")]
        {
            restore_micro_checkpoint(*self.micro_checkpoint_index.get().ok_or_else(|| {
                anyhow!("Not using snapshots and no micro checkpoint index present")
            })?)?;

            discard_future()?;
        }

        Ok(())
    }

    /// Whether the initial snapshot should be restored at the current iteration boundary.
    ///
    /// This is evaluated after `self.iterations` has been incremented.
    pub fn should_restore_snapshot_this_iteration(&self) -> bool {
        match self.snapshot_restore_interval {
            SnapshotRestorePolicy::Never => false,
            SnapshotRestorePolicy::Always => true,
            SnapshotRestorePolicy::Every(n) => self.iterations.is_multiple_of(n),
        }
    }

    /// Whether an initial snapshot has been saved
    pub fn have_initial_snapshot(&self) -> bool {
        let have = if cfg!(simics_version = "7") {
            self.snapshot_name.get().is_some()
        } else if cfg!(simics_version = "6") {
            self.snapshot_name.get().is_some() && self.micro_checkpoint_index.get().is_some()
        } else {
            error!(self.as_conf_object(), "Unsupported SIMICS version");
            false
        };
        have
    }

    /// Resume the simulation from a stop handler
    pub fn resume(&self) -> Result<()> {
        debug!(self.as_conf_object(), "Resuming simulation");

        run_alone(|| {
            continue_simulation(0)?;
            Ok(())
        })?;

        Ok(())
    }

    /// Resume after a harness start. `first` is whether this start prepared the first
    /// testcase of a `repro` call or of the fuzzing loop: that one waits for an external
    /// resume when a replay was asked not to continue by itself.
    pub fn resume_after_start(&mut self, first: bool) -> Result<()> {
        // The point `reverse-to start` goes back to after a reproduced execution, set
        // once the first testcase is prepared, in a session that fuzzed before or not.
        // Simics 7 has no bookmarks: `repro` is called again instead.
        if self.replay.is_some() && !self.repro_bookmark_set {
            #[cfg(simics_version = "6")]
            free_attribute(run_command("set-bookmark start")?)?;
            self.repro_bookmark_set = true;
        }

        if first && self.replay.is_some() && !self.repro_auto_continue {
            info!(
                self.as_conf_object(),
                "Repro testcase prepared; waiting for external resume."
            );

            return Ok(());
        }

        self.resume()
    }
}

impl Tsffs {
    /// Get a testcase from the fuzzer and write it to memory along with, optionally, a size
    pub fn get_and_write_testcase(&mut self) -> Result<()> {
        let testcase = self.get_testcase()?;

        // TODO: Fix cloning - refcell?
        let start_info = self
            .start_info
            .get()
            .ok_or_else(|| anyhow!("No start info"))?
            .clone();

        let start_processor = self
            .start_processor()
            .ok_or_else(|| anyhow!("No start processor"))?;

        start_processor.write_start(testcase.testcase.bytes(), &start_info)?;

        Ok(())
    }

    /// Post a new timeout event on the start processor with the configured timeout in
    /// seconds
    pub fn post_timeout_event(&mut self) -> Result<()> {
        let tsffs_ptr = self.as_conf_object_mut();
        let start_processor = self
            .start_processor()
            .ok_or_else(|| anyhow!("No start processor"))?;
        let start_processor_time = start_processor.cycle().get_time()?;
        let start_processor_cpu = start_processor.cpu();
        let start_processor_clock = object_clock(start_processor_cpu)?;
        let timeout_time = self.timeout + start_processor_time;
        trace!(
            self.as_conf_object(),
            "Posting event on processor at time {} for {}s (time {})",
            start_processor_time,
            self.timeout,
            timeout_time
        );
        self.timeout_event
            .get_mut()
            .ok_or_else(|| anyhow!("No timeout event set"))?
            .post_time(
                start_processor_cpu,
                start_processor_clock,
                self.timeout,
                move |_obj| {
                    let tsffs: &'static mut Tsffs = tsffs_ptr.into();
                    tsffs
                        .stop_simulation(StopReason::Solution {
                            kind: SolutionKind::Timeout,
                        })
                        .expect("Error calling timeout callback");
                },
            )?;

        Ok(())
    }

    /// Cancel a pending timeout event, if there is one. Used when execution reaches a
    /// solution or normal stop condition before a timeout occurs.
    pub fn cancel_timeout_event(&mut self) -> Result<()> {
        if let Some(start_processor) = self.start_processor() {
            let start_processor_time = start_processor.cycle().get_time()?;
            let start_processor_cpu = start_processor.cpu();
            let start_processor_clock = object_clock(start_processor_cpu)?;
            match self
                .timeout_event
                .get()
                .ok_or_else(|| anyhow!("No timeout event set"))?
                .find_next_time(start_processor_clock, start_processor_cpu)
            {
                Ok(next_time) => trace!(
                    self.as_conf_object(),
                    "Cancelling event with next time {} (current time {})",
                    next_time,
                    start_processor_time
                ),
                // NOTE: This is not an error, it almost always means we did not find a next
                // time, which always happens if the timeout goes off.
                Err(e) => trace!(
                    self.as_conf_object(),
                    "Not cancelling event with next time due to error: {e}"
                ),
            }
            self.timeout_event
                .get()
                .ok_or_else(|| anyhow!("No timeout event set"))?
                .cancel_time(start_processor_cpu, start_processor_clock)?;
        }
        Ok(())
    }

    pub fn save_symbolic_coverage(&mut self) -> Result<()> {
        if self.symbolic_coverage_directory.is_dir() {
            create_dir_all(&self.symbolic_coverage_directory)?;
        }

        debug!(
            self.as_conf_object(),
            "Saving symbolic coverage to {}",
            self.symbolic_coverage_directory.display()
        );

        self.coverage.to_html(&self.symbolic_coverage_directory)?;

        debug!(
            self.as_conf_object(),
            "Symbolic coverage saved to {}",
            self.symbolic_coverage_directory.display()
        );

        Ok(())
    }

    /// Save the current execution trace to a file
    pub fn save_execution_trace(&mut self) -> Result<()> {
        let mut hasher = DefaultHasher::new();
        self.execution_trace.hash(&mut hasher);
        let hash = hasher.finish();

        if !self.execution_trace_directory.is_dir() {
            create_dir_all(&self.execution_trace_directory)?;
        }

        let trace_path = self
            .execution_trace_directory
            .join(format!("{:x}.json", hash));

        if !trace_path.exists() {
            let trace_file = File::create(&trace_path)?;
            to_writer(trace_file, &self.execution_trace)?;
        }
        Ok(())
    }
}

#[simics_init(name = "tsffs", class = "tsffs")]
/// Initialize TSFFS
fn init() {
    let tsffs = Tsffs::create().expect("Failed to create class tsffs");
    config::register(tsffs).expect("Failed to register config interface for tsffs");
    fuzz::register(tsffs).expect("Failed to register fuzz interface for tsffs");
    run_python(indoc! {r#"
        def init_tsffs_cmd():
            try:
                global tsffs
                tsffs = SIM_create_object(SIM_get_class("tsffs"), "tsffs", [])
            except Exception as e:
                raise CliError(f"Failed to create tsffs: {e}")
            
            print("TSFFS initialized. Configure and use it as @tsffs.")
    "#})
    .expect("Failed to run python");
    // NOTE: The result of `new_command` is bound to a variable so that this snippet is a
    // statement rather than an expression. `SIM_run_python` converts the value of a trailing
    // expression to an `attr_value_t`, and newer Simics Base versions return a `CliCommand`
    // object from `new_command` rather than `None`. That object has no `attr_value_t`
    // representation, so the conversion raises `SimExc_Type` even though the command itself
    // was registered successfully. Binding the result avoids the conversion entirely.
    run_python(indoc! {r#"
        _tsffs_init_command = new_command(
            "init-tsffs",
            init_tsffs_cmd,
            [],
            type = ["Fuzzing"],
            see_also = [],
            short = "Initialize the TSFFS fuzzer",
            doc = "Initialize the TSFFS fuzzer"
        )
    "#})
    .expect("Failed to run python");
}
