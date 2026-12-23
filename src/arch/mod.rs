// Copyright (C) 2024 Intel Corporation
// SPDX-License-Identifier: Apache-2.0

//! Architecture specific data and definitions

use self::{
    aarch64::AArch64ArchitectureOperations, arm::ARMArchitectureOperations,
    ppe42::PPE42ArchitectureOperations, risc_v::RISCVArchitectureOperations,
    x86::X86ArchitectureOperations, x86_64::X86_64ArchitectureOperations,
};
use crate::{
    magic::MagicNumber,
    tracer::{DecodedComparison, DecodedInstruction, TraceEntry},
    traits::TracerDisassembler,
    ManualStartAddress, ManualStartInfo, StartInfo, StartPhysicalAddress, StartSize,
};
use anyhow::anyhow;
use anyhow::{bail, ensure, Context, Error, Result};
use raw_cstr::AsRawCstr;
use simics::{
    api::{
        get_attribute, get_class, get_class_interface, get_interface, read_phys_memory,
        sys::instruction_handle_t, write_byte, Access, AttrValueType, ConfObject,
        CpuCachedInstructionInterface, CpuInstructionQueryInterface,
        CpuInstrumentationSubscribeInterface, CycleInterface, IntRegisterInterface,
        ProcessorInfoV2Interface,
    },
    read_byte,
};
use std::{fmt::Debug, str::FromStr};

pub mod aarch64;
pub mod arm;
pub mod ppe42;
pub mod risc_v;
pub mod x86;
pub mod x86_64;

#[derive(Debug, Clone)]
/// An architecture hint that can be parsed from a string
pub(crate) enum ArchitectureHint {
    /// The architecture is x86_64
    X86_64,
    /// The architecture is i386
    I386,
    /// The architecture is RISCV
    Riscv,
    /// The architecture is arm
    Arm,
    /// The architecture is aarch64
    Aarch64,
    /// The architecture is PPE42 (PowerPC Processor Embedded 42)
    Ppe42,
}

impl FromStr for ArchitectureHint {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "x86-64" => Self::X86_64,
            "i386" | "i486" | "i586" | "i686" | "ia-32" | "x86" => Self::I386,
            "riscv" | "risc-v" | "riscv32" | "riscv64" => Self::Riscv,
            "armv4" | "armv5" | "armv6" | "armv7" | "arm" | "arm32" => Self::Arm,
            "aarch64" | "armv8" | "arm64" => Self::Aarch64,
            "ppe42" | "ppc" | "powerpc" | "ppc32" => Self::Ppe42,
            _ => bail!("Unknown hint: {}", s),
        })
    }
}

impl From<ArchitectureHint> for AttrValueType {
    fn from(val: ArchitectureHint) -> Self {
        match val {
            ArchitectureHint::X86_64 => "x86-64",
            ArchitectureHint::I386 => "i386",
            ArchitectureHint::Riscv => "risc-v",
            ArchitectureHint::Arm => "arm",
            ArchitectureHint::Aarch64 => "aarch64",
            ArchitectureHint::Ppe42 => "ppc",
        }
        .into()
    }
}

impl ArchitectureHint {
    /// Return the architecture for the given CPU object
    pub fn architecture(&self, cpu: *mut ConfObject) -> Result<Architecture> {
        Ok(match self {
            ArchitectureHint::X86_64 => {
                Architecture::X86_64(X86_64ArchitectureOperations::new_unchecked(cpu)?)
            }
            ArchitectureHint::I386 => {
                Architecture::I386(X86ArchitectureOperations::new_unchecked(cpu)?)
            }
            ArchitectureHint::Riscv => {
                Architecture::Riscv(RISCVArchitectureOperations::new_unchecked(cpu)?)
            }
            ArchitectureHint::Arm => {
                Architecture::Arm(ARMArchitectureOperations::new_unchecked(cpu)?)
            }
            ArchitectureHint::Aarch64 => {
                Architecture::Aarch64(AArch64ArchitectureOperations::new_unchecked(cpu)?)
            }
            ArchitectureHint::Ppe42 => {
                Architecture::Ppe42(PPE42ArchitectureOperations::new_unchecked(cpu)?)
            }
        })
    }
}

pub(crate) enum Architecture {
    /// The x86_64 architecture
    X86_64(X86_64ArchitectureOperations),
    /// The i386 architecture
    I386(X86ArchitectureOperations),
    /// The RISC-V architecture
    Riscv(RISCVArchitectureOperations),
    /// The ARM architecture (v7 and below)
    Arm(ARMArchitectureOperations),
    /// The AARCH64 architecture (v8 and above)
    Aarch64(AArch64ArchitectureOperations),
    /// The PPE42 architecture (PowerPC Processor Embedded 42)
    Ppe42(PPE42ArchitectureOperations),
}

impl Debug for Architecture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Architecture::X86_64(_) => "x86-64",
                Architecture::I386(_) => "i386",
                Architecture::Riscv(_) => "risc-v",
                Architecture::Arm(_) => "arm",
                Architecture::Aarch64(_) => "aarch64",
                Architecture::Ppe42(_) => "ppe42",
            }
        )
    }
}

/// Check that `cpu` supports selective cached-instruction instrumentation and return its
/// cached-instruction interface. Individual methods are checked, not just interface presence.
pub(crate) fn cached_instruction_interface(
    cpu: *mut ConfObject,
    cmplog: bool,
) -> Result<CpuCachedInstructionInterface> {
    let class = get_class(String::try_from(get_attribute(cpu, "classname")?)?)?;
    let cached = get_class_interface::<CpuCachedInstructionInterface>(class)
        .context("selective instrumentation requires cpu_cached_instruction")?;
    let cached = unsafe { cached.as_ref() }
        .ok_or_else(|| anyhow!("CPU has no cpu_cached_instruction interface"))?;
    ensure!(
        cached.register_instruction_after_cb.is_some()
            && (!cmplog || cached.register_instruction_before_cb.is_some()),
        "CPU lacks required cached instruction execution callbacks"
    );
    let subscribe = get_class_interface::<CpuInstrumentationSubscribeInterface>(class)?;
    ensure!(
        unsafe { subscribe.as_ref() }
            .is_some_and(|interface| interface.register_cached_instruction_cb.is_some()),
        "CPU lacks register_cached_instruction_cb"
    );
    Ok(get_interface(cpu)?)
}

/// Selective cached-instruction instrumentation, implemented for x86-64 and i386.
impl Architecture {
    pub(crate) fn enable_cached_instrumentation(&mut self, cmplog: bool) -> Result<()> {
        match self {
            Architecture::X86_64(arch) => arch.enable_cached_instrumentation(cmplog),
            Architecture::I386(arch) => arch.enable_cached_instrumentation(cmplog),
            _ => bail!("only supported on x86-64 and i386"),
        }
    }

    pub(crate) fn decode_cached_instruction(
        &mut self,
        handle: *mut instruction_handle_t,
    ) -> Result<DecodedInstruction> {
        match self {
            Architecture::X86_64(arch) => arch.decode_cached_instruction(handle),
            Architecture::I386(arch) => arch.decode_cached_instruction(handle),
            _ => bail!("only supported on x86-64 and i386"),
        }
    }

    pub(crate) fn cached_instruction(&mut self) -> Option<&mut CpuCachedInstructionInterface> {
        match self {
            Architecture::X86_64(arch) => arch.cached_instruction.as_mut(),
            Architecture::I386(arch) => arch.cached_instruction.as_mut(),
            _ => None,
        }
    }

    pub(crate) fn trace_decoded_cmp(
        &mut self,
        comparison: &DecodedComparison,
    ) -> Result<TraceEntry> {
        match self {
            Architecture::X86_64(arch) => arch.trace_decoded_cmp(comparison),
            Architecture::I386(arch) => arch.trace_decoded_cmp(comparison),
            _ => bail!("only supported on x86-64 and i386"),
        }
    }
}

/// Each architecture must provide a struct that performs architecture-specific operations
pub trait ArchitectureOperations {
    const INDEX_SELECTOR_REGISTER: &'static str;
    const ARGUMENT_REGISTER_0: &'static str;
    const ARGUMENT_REGISTER_1: &'static str;
    const ARGUMENT_REGISTER_2: &'static str;
    const POINTER_WIDTH_OVERRIDE: Option<i32> = None;
    /// If true, addresses are treated as physical (no logical-to-physical translation)
    /// This is useful for embedded processors without MMU or with identity mapping
    const USE_PHYSICAL_ADDRESSES: bool = false;
    const BYTE_ORDER_BIG_ENDIAN: bool = false;

    /// Create a new instance of the architecture operations
    fn new(cpu: *mut ConfObject) -> Result<Self>
    where
        Self: Sized;

    /// Create a new instance of the architecture operations without checking the CPU
    fn new_unchecked(_: *mut ConfObject) -> Result<Self>
    where
        Self: Sized,
    {
        bail!("Invalid CPU");
    }

    /// Map a magic number that is encoded in a platform-specific way
    fn platform_magic_number(_cpu: *mut ConfObject, _magic_number: i64) -> Option<MagicNumber>
    where
        Self: Sized,
    {
        None
    }

    /// Return the saved CPU object for this archtiecture
    fn cpu(&self) -> *mut ConfObject;

    /// Return a mutable reference to the disassembler for this architecture
    fn disassembler(&mut self) -> &mut dyn TracerDisassembler;

    /// Return a mutable reference to the interface for reading and writing registers
    fn int_register(&mut self) -> &mut IntRegisterInterface;

    /// Return a mutable reference to the interface for reading processor information
    fn processor_info_v2(&mut self) -> &mut ProcessorInfoV2Interface;

    /// Return a mutable reference to the interface for querying CPU instructions
    fn cpu_instruction_query(&mut self) -> &mut CpuInstructionQueryInterface;

    /// Return a mutable reference to the interface for subscribing to CPU instrumentation events
    #[allow(dead_code)]
    fn cpu_instrumentation_subscribe(&mut self) -> &mut CpuInstrumentationSubscribeInterface;

    /// Return a mutable reference to the interface for querying CPU cycles and timing
    fn cycle(&mut self) -> &mut CycleInterface;

    /// Return the value of the magic index selector register, which is used to determine
    /// whether a magic instruction should be used or skipped.
    fn get_magic_index_selector(&mut self) -> Result<u64> {
        Ok(self
            .int_register()
            .get_number(Self::INDEX_SELECTOR_REGISTER.as_raw_cstr()?)
            .and_then(|n| self.int_register().read(n))?)
    }

    /// Get the magic start information from the harness which takes the arguments:
    ///
    /// - buffer: The address of the buffer containing the testcase
    /// - size_ptr: A pointer to a pointer-sized variable containing the size of the testcase
    fn get_magic_start_buffer_ptr_size_ptr(&mut self) -> Result<StartInfo> {
        let buffer_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_0.as_raw_cstr()?)?;
        let size_ptr_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_1.as_raw_cstr()?)?;
        let buffer_logical_address = self.int_register().read(buffer_register_number)?;
        let size_ptr_logical_address = self.int_register().read(size_ptr_register_number)?;

        // For architectures that use physical addresses directly (like embedded processors),
        // skip the logical-to-physical translation
        let (buffer_physical_address, buffer_is_virtual) = if Self::USE_PHYSICAL_ADDRESSES {
            (buffer_logical_address, false)
        } else {
            let buffer_physical_address_block = self
                .processor_info_v2()
                .logical_to_physical(buffer_logical_address, Access::Sim_Access_Read)?;
            ensure!(
                buffer_physical_address_block.valid != 0,
                "Invalid linear address found in magic start buffer register {buffer_register_number}: {buffer_logical_address:#x}"
            );
            (
                buffer_physical_address_block.address,
                buffer_physical_address_block.address != buffer_logical_address,
            )
        };

        let (size_ptr_physical_address, _size_ptr_is_virtual) = if Self::USE_PHYSICAL_ADDRESSES {
            (size_ptr_logical_address, false)
        } else {
            let size_ptr_physical_address_block = self
                .processor_info_v2()
                .logical_to_physical(size_ptr_logical_address, Access::Sim_Access_Read)?;
            ensure!(
                size_ptr_physical_address_block.valid != 0,
                "Invalid linear address found in magic start size register {size_ptr_register_number}: {size_ptr_logical_address:#x}"
            );
            (
                size_ptr_physical_address_block.address,
                size_ptr_physical_address_block.address != size_ptr_logical_address,
            )
        };

        let size_size = self.size_width()?;

        let size = read_phys_memory(self.cpu(), size_ptr_physical_address, size_size)?;

        let contents = (0..size)
            .map(|i| {
                read_byte(
                    self.processor_info_v2().get_physical_memory()?,
                    buffer_physical_address + i,
                )
                .map_err(|e| {
                    anyhow!(
                        "Failed to read byte at {:#x}: {}",
                        buffer_physical_address + i,
                        e
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(StartInfo::builder()
            .address(if buffer_is_virtual {
                StartPhysicalAddress::WasVirtual(buffer_physical_address)
            } else {
                StartPhysicalAddress::WasPhysical(buffer_physical_address)
            })
            .contents(contents)
            .size(StartSize::SizePtr {
                address: if Self::USE_PHYSICAL_ADDRESSES {
                    StartPhysicalAddress::WasPhysical(size_ptr_physical_address)
                } else if size_ptr_physical_address != size_ptr_logical_address {
                    StartPhysicalAddress::WasVirtual(size_ptr_physical_address)
                } else {
                    StartPhysicalAddress::WasPhysical(size_ptr_physical_address)
                },
                maximum_size: size as usize,
            })
            .build())
    }

    /// Get the magic start information from the harness which takes the arguments:
    ///
    /// - buffer: The address of the buffer containing the testcase
    /// - size_val: The maximum size of the testcase
    fn get_magic_start_buffer_ptr_size_val(&mut self) -> Result<StartInfo> {
        let buffer_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_0.as_raw_cstr()?)?;
        let size_val_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_1.as_raw_cstr()?)?;
        let buffer_logical_address = self.int_register().read(buffer_register_number)?;
        let size_val = self.int_register().read(size_val_register_number)?;
        let buffer_physical_address_block = self
            .processor_info_v2()
            .logical_to_physical(buffer_logical_address, Access::Sim_Access_Read)?;

        ensure!(
            buffer_physical_address_block.valid != 0,
            "Invalid linear address found in magic start buffer register {buffer_register_number}: {buffer_logical_address:#x}"
        );

        let contents = (0..size_val)
            .map(|i| {
                read_byte(
                    self.processor_info_v2().get_physical_memory()?,
                    buffer_physical_address_block.address + i,
                )
                .map_err(|e| {
                    anyhow!(
                        "Failed to read byte at {:#x}: {}",
                        buffer_physical_address_block.address + i,
                        e
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(StartInfo::builder()
            .address(
                if buffer_physical_address_block.address != buffer_logical_address {
                    StartPhysicalAddress::WasVirtual(buffer_physical_address_block.address)
                } else {
                    StartPhysicalAddress::WasPhysical(buffer_physical_address_block.address)
                },
            )
            .contents(contents)
            .size(StartSize::MaxSize(size_val as usize))
            .build())
    }

    /// Get the magic start information from the harness which takes the arguments:
    ///
    /// - buffer: The address of the buffer containing the testcase
    /// - size_ptr: A pointer to a pointer-sized variable to which the size is written
    /// - size_val: The maximum size of the testcase
    fn get_magic_start_buffer_ptr_size_ptr_val(&mut self) -> Result<StartInfo> {
        let buffer_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_0.as_raw_cstr()?)?;
        let size_ptr_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_1.as_raw_cstr()?)?;
        let size_val_register_number = self
            .int_register()
            .get_number(Self::ARGUMENT_REGISTER_2.as_raw_cstr()?)?;

        let buffer_logical_address = self.int_register().read(buffer_register_number)?;
        let size_ptr_logical_address = self.int_register().read(size_ptr_register_number)?;
        let size_val = self.int_register().read(size_val_register_number)?;

        let buffer_physical_address_block = self
            .processor_info_v2()
            .logical_to_physical(buffer_logical_address, Access::Sim_Access_Read)?;

        let size_ptr_physical_address_block = self
            .processor_info_v2()
            .logical_to_physical(size_ptr_logical_address, Access::Sim_Access_Read)?;

        ensure!(
            buffer_physical_address_block.valid != 0,
            "Invalid linear address found in magic start buffer register {buffer_register_number}: {buffer_logical_address:#x}"
        );
        ensure!(
            size_ptr_physical_address_block.valid != 0,
            "Invalid linear address found in magic start size register {size_ptr_register_number}: {size_ptr_logical_address:#x}"
        );

        let contents = (0..size_val)
            .map(|i| {
                read_byte(
                    self.processor_info_v2().get_physical_memory()?,
                    buffer_physical_address_block.address + i,
                )
                .map_err(|e| {
                    anyhow!(
                        "Failed to read byte at {:#x}: {}",
                        buffer_physical_address_block.address + i,
                        e
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(StartInfo::builder()
            .address(
                if buffer_physical_address_block.address != buffer_logical_address {
                    StartPhysicalAddress::WasVirtual(buffer_physical_address_block.address)
                } else {
                    StartPhysicalAddress::WasPhysical(buffer_physical_address_block.address)
                },
            )
            .contents(contents)
            .size(StartSize::SizePtrAndMaxSize {
                address: if size_ptr_physical_address_block.address != size_ptr_logical_address {
                    StartPhysicalAddress::WasVirtual(size_ptr_physical_address_block.address)
                } else {
                    StartPhysicalAddress::WasPhysical(size_ptr_physical_address_block.address)
                },
                maximum_size: size_val as usize,
            })
            .build())
    }

    /// Returns the address and whether the address is virtual for the testcase buffer used by
    /// the manual start functionality
    fn get_manual_start_info(&mut self, info: &ManualStartInfo) -> Result<StartInfo> {
        let buffer_physical_address = if Self::USE_PHYSICAL_ADDRESSES {
            // For embedded processors, treat all addresses as physical
            info.address.address()
        } else if matches!(info.address, ManualStartAddress::Virtual(_)) {
            let physical_address_block = self
                .processor_info_v2()
                // NOTE: Do we need to support segmented memory via logical_to_physical?
                .logical_to_physical(
                    match info.address {
                        ManualStartAddress::Virtual(address) => address,
                        ManualStartAddress::Physical(address) => address,
                    },
                    Access::Sim_Access_Read,
                )?;

            if physical_address_block.valid == 0 {
                bail!(
                    "Invalid linear address for given buffer address {:?}",
                    info.address
                );
            }

            physical_address_block.address
        } else {
            info.address.address()
        };

        let address = StartPhysicalAddress::WasPhysical(buffer_physical_address);

        let size = match &info.size {
            crate::ManualStartSize::SizePtr { address } => {
                let address = if Self::USE_PHYSICAL_ADDRESSES {
                    // For embedded processors, treat size pointer as physical
                    StartPhysicalAddress::WasPhysical(address.address())
                } else {
                    match address {
                        ManualStartAddress::Virtual(v) => {
                            let physical_address = self
                                .processor_info_v2()
                                .logical_to_physical(*v, Access::Sim_Access_Read)?;

                            if physical_address.valid == 0 {
                                bail!("Invalid linear address given for start buffer : {v:#x}");
                            }

                            StartPhysicalAddress::WasVirtual(physical_address.address)
                        }
                        ManualStartAddress::Physical(p) => StartPhysicalAddress::WasPhysical(*p),
                    }
                };

                let size_size = self.size_width()?;
                let maximum_size =
                    read_phys_memory(self.cpu(), address.physical_address(), size_size)? as usize;
                StartSize::SizePtr {
                    address,
                    maximum_size,
                }
            }
            crate::ManualStartSize::MaxSize(maximum_size) => StartSize::MaxSize(*maximum_size),
            crate::ManualStartSize::SizePtrAndMaxSize {
                address,
                maximum_size,
            } => {
                let address = match address {
                    ManualStartAddress::Virtual(v) => {
                        let physical_address = self
                            .processor_info_v2()
                            .logical_to_physical(*v, Access::Sim_Access_Read)?;

                        if physical_address.valid == 0 {
                            bail!("Invalid linear address given for start buffer : {v:#x}");
                        }

                        StartPhysicalAddress::WasVirtual(physical_address.address)
                    }
                    ManualStartAddress::Physical(p) => StartPhysicalAddress::WasPhysical(*p),
                };

                StartSize::SizePtrAndMaxSize {
                    address,
                    maximum_size: *maximum_size,
                }
            }
        };

        let contents = (0..size.maximum_size())
            .map(|i| {
                read_byte(
                    self.processor_info_v2().get_physical_memory()?,
                    buffer_physical_address + i as u64,
                )
                .map_err(|e| {
                    anyhow!(
                        "Failed to read byte at {:#x}: {}",
                        buffer_physical_address + i as u64,
                        e
                    )
                })
            })
            .collect::<Result<Vec<_>>>()?;

        Ok(StartInfo::builder()
            .address(address)
            .contents(contents)
            .size(size)
            .build())
    }

    /// Width in bytes of the size variable the harness passes by pointer. The maximum size is
    /// read with this width and the testcase size is written back with it.
    fn size_width(&mut self) -> Result<i32> {
        if let Some(width) = Self::POINTER_WIDTH_OVERRIDE {
            Ok(width)
        } else {
            Ok(self.processor_info_v2().get_logical_address_width()? / u8::BITS as i32)
        }
    }

    fn write_start(&mut self, testcase: &[u8], info: &StartInfo) -> Result<()> {
        let mut testcase = testcase.to_vec();
        // NOTE: The size is written back with the same width it was read with
        let size_width = self.size_width()? as usize;

        let physical_memory = self.processor_info_v2().get_physical_memory()?;

        testcase.truncate(info.size.maximum_size());

        testcase.iter().enumerate().try_for_each(|(i, c)| {
            let physical_address = info.address.physical_address() + (i as u64);
            write_byte(physical_memory, physical_address, *c)
        })?;

        if let Some(size_address) = info.size.physical_address().map(|s| s.physical_address()) {
            let len_bytes = if Self::BYTE_ORDER_BIG_ENDIAN {
                let be_bytes = testcase.len().to_be_bytes();
                be_bytes[be_bytes.len().saturating_sub(size_width)..].to_vec()
            } else {
                testcase
                    .len()
                    .to_le_bytes()
                    .iter()
                    .take(size_width)
                    .copied()
                    .collect::<Vec<u8>>()
            };

            len_bytes.iter().enumerate().try_for_each(|(i, c)| {
                let physical_address = size_address + (i as u64);
                write_byte(physical_memory, physical_address, *c)
            })?;
        }

        Ok(())
    }

    fn trace_pc(&mut self, instruction_query: *mut instruction_handle_t) -> Result<TraceEntry>;
    fn trace_cmp(&mut self, instruction_query: *mut instruction_handle_t) -> Result<TraceEntry>;
}

impl ArchitectureOperations for Architecture {
    const INDEX_SELECTOR_REGISTER: &'static str = "";
    const ARGUMENT_REGISTER_0: &'static str = "";
    const ARGUMENT_REGISTER_1: &'static str = "";
    const ARGUMENT_REGISTER_2: &'static str = "";

    fn new(cpu: *mut ConfObject) -> Result<Self>
    where
        Self: Sized,
    {
        // Otherwise fall through and try other architectures
        if let Ok(ppe42) = PPE42ArchitectureOperations::new(cpu) {
            return Ok(Self::Ppe42(ppe42));
        }

        if let Ok(x86_64) = X86_64ArchitectureOperations::new(cpu) {
            return Ok(Self::X86_64(x86_64));
        }

        if let Ok(x86) = X86ArchitectureOperations::new(cpu) {
            return Ok(Self::I386(x86));
        }

        if let Ok(riscv) = RISCVArchitectureOperations::new(cpu) {
            return Ok(Self::Riscv(riscv));
        }

        if let Ok(arm) = ARMArchitectureOperations::new(cpu) {
            return Ok(Self::Arm(arm));
        }

        if let Ok(aarch64) = AArch64ArchitectureOperations::new(cpu) {
            return Ok(Self::Aarch64(aarch64));
        }

        bail!("Unsupported architecture");
    }

    fn platform_magic_number(cpu: *mut ConfObject, magic_number: i64) -> Option<MagicNumber> {
        PPE42ArchitectureOperations::platform_magic_number(cpu, magic_number)
    }

    fn cpu(&self) -> *mut ConfObject {
        match self {
            Architecture::X86_64(x86_64) => x86_64.cpu(),
            Architecture::I386(i386) => i386.cpu(),
            Architecture::Riscv(riscv) => riscv.cpu(),
            Architecture::Arm(arm) => arm.cpu(),
            Architecture::Aarch64(aarch64) => aarch64.cpu(),
            Architecture::Ppe42(ppe42) => ppe42.cpu(),
        }
    }

    fn disassembler(&mut self) -> &mut dyn TracerDisassembler {
        match self {
            Architecture::X86_64(x86_64) => x86_64.disassembler(),
            Architecture::I386(i386) => i386.disassembler(),
            Architecture::Riscv(riscv) => riscv.disassembler(),
            Architecture::Arm(arm) => arm.disassembler(),
            Architecture::Aarch64(aarch64) => aarch64.disassembler(),
            Architecture::Ppe42(ppe42) => ppe42.disassembler(),
        }
    }

    fn int_register(&mut self) -> &mut IntRegisterInterface {
        match self {
            Architecture::X86_64(x86_64) => x86_64.int_register(),
            Architecture::I386(i386) => i386.int_register(),
            Architecture::Riscv(riscv) => riscv.int_register(),
            Architecture::Arm(arm) => arm.int_register(),
            Architecture::Aarch64(aarch64) => aarch64.int_register(),
            Architecture::Ppe42(ppe42) => ppe42.int_register(),
        }
    }

    fn processor_info_v2(&mut self) -> &mut ProcessorInfoV2Interface {
        match self {
            Architecture::X86_64(x86_64) => x86_64.processor_info_v2(),
            Architecture::I386(i386) => i386.processor_info_v2(),
            Architecture::Riscv(riscv) => riscv.processor_info_v2(),
            Architecture::Arm(arm) => arm.processor_info_v2(),
            Architecture::Aarch64(aarch64) => aarch64.processor_info_v2(),
            Architecture::Ppe42(ppe42) => ppe42.processor_info_v2(),
        }
    }

    fn cpu_instruction_query(&mut self) -> &mut CpuInstructionQueryInterface {
        match self {
            Architecture::X86_64(x86_64) => x86_64.cpu_instruction_query(),
            Architecture::I386(i386) => i386.cpu_instruction_query(),
            Architecture::Riscv(riscv) => riscv.cpu_instruction_query(),
            Architecture::Arm(arm) => arm.cpu_instruction_query(),
            Architecture::Aarch64(aarch64) => aarch64.cpu_instruction_query(),
            Architecture::Ppe42(ppe42) => ppe42.cpu_instruction_query(),
        }
    }

    fn cpu_instrumentation_subscribe(&mut self) -> &mut CpuInstrumentationSubscribeInterface {
        match self {
            Architecture::X86_64(x86_64) => x86_64.cpu_instrumentation_subscribe(),
            Architecture::I386(i386) => i386.cpu_instrumentation_subscribe(),
            Architecture::Riscv(riscv) => riscv.cpu_instrumentation_subscribe(),
            Architecture::Arm(arm) => arm.cpu_instrumentation_subscribe(),
            Architecture::Aarch64(aarch64) => aarch64.cpu_instrumentation_subscribe(),
            Architecture::Ppe42(ppe42) => ppe42.cpu_instrumentation_subscribe(),
        }
    }

    fn cycle(&mut self) -> &mut CycleInterface {
        match self {
            Architecture::X86_64(x86_64) => x86_64.cycle(),
            Architecture::I386(i386) => i386.cycle(),
            Architecture::Riscv(riscv) => riscv.cycle(),
            Architecture::Arm(arm) => arm.cycle(),
            Architecture::Aarch64(aarch64) => aarch64.cycle(),
            Architecture::Ppe42(ppe42) => ppe42.cycle(),
        }
    }

    fn get_magic_index_selector(&mut self) -> Result<u64> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.get_magic_index_selector(),
            Architecture::I386(i386) => i386.get_magic_index_selector(),
            Architecture::Riscv(riscv) => riscv.get_magic_index_selector(),
            Architecture::Arm(arm) => arm.get_magic_index_selector(),
            Architecture::Aarch64(aarch64) => aarch64.get_magic_index_selector(),
            Architecture::Ppe42(ppe42) => ppe42.get_magic_index_selector(),
        }
    }

    fn get_magic_start_buffer_ptr_size_ptr(&mut self) -> Result<StartInfo> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.get_magic_start_buffer_ptr_size_ptr(),
            Architecture::I386(i386) => i386.get_magic_start_buffer_ptr_size_ptr(),
            Architecture::Riscv(riscv) => riscv.get_magic_start_buffer_ptr_size_ptr(),
            Architecture::Arm(arm) => arm.get_magic_start_buffer_ptr_size_ptr(),
            Architecture::Aarch64(aarch64) => aarch64.get_magic_start_buffer_ptr_size_ptr(),
            Architecture::Ppe42(ppe42) => ppe42.get_magic_start_buffer_ptr_size_ptr(),
        }
    }

    fn get_magic_start_buffer_ptr_size_val(&mut self) -> Result<StartInfo> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.get_magic_start_buffer_ptr_size_val(),
            Architecture::I386(i386) => i386.get_magic_start_buffer_ptr_size_val(),
            Architecture::Riscv(riscv) => riscv.get_magic_start_buffer_ptr_size_val(),
            Architecture::Arm(arm) => arm.get_magic_start_buffer_ptr_size_val(),
            Architecture::Aarch64(aarch64) => aarch64.get_magic_start_buffer_ptr_size_val(),
            Architecture::Ppe42(ppe42) => ppe42.get_magic_start_buffer_ptr_size_val(),
        }
    }

    fn get_magic_start_buffer_ptr_size_ptr_val(&mut self) -> Result<StartInfo> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.get_magic_start_buffer_ptr_size_ptr_val(),
            Architecture::I386(i386) => i386.get_magic_start_buffer_ptr_size_ptr_val(),
            Architecture::Riscv(riscv) => riscv.get_magic_start_buffer_ptr_size_ptr_val(),
            Architecture::Arm(arm) => arm.get_magic_start_buffer_ptr_size_ptr_val(),
            Architecture::Aarch64(aarch64) => aarch64.get_magic_start_buffer_ptr_size_ptr_val(),
            Architecture::Ppe42(ppe42) => ppe42.get_magic_start_buffer_ptr_size_ptr_val(),
        }
    }

    fn get_manual_start_info(&mut self, info: &ManualStartInfo) -> Result<StartInfo> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.get_manual_start_info(info),
            Architecture::I386(i386) => i386.get_manual_start_info(info),
            Architecture::Riscv(riscv) => riscv.get_manual_start_info(info),
            Architecture::Arm(arm) => arm.get_manual_start_info(info),
            Architecture::Aarch64(aarch64) => aarch64.get_manual_start_info(info),
            Architecture::Ppe42(ppe42) => ppe42.get_manual_start_info(info),
        }
    }

    fn size_width(&mut self) -> Result<i32> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.size_width(),
            Architecture::I386(i386) => i386.size_width(),
            Architecture::Riscv(riscv) => riscv.size_width(),
            Architecture::Arm(arm) => arm.size_width(),
            Architecture::Aarch64(aarch64) => aarch64.size_width(),
            Architecture::Ppe42(ppe42) => ppe42.size_width(),
        }
    }

    fn write_start(&mut self, testcase: &[u8], info: &StartInfo) -> Result<()> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.write_start(testcase, info),
            Architecture::I386(i386) => i386.write_start(testcase, info),
            Architecture::Riscv(riscv) => riscv.write_start(testcase, info),
            Architecture::Arm(arm) => arm.write_start(testcase, info),
            Architecture::Aarch64(aarch64) => aarch64.write_start(testcase, info),
            Architecture::Ppe42(ppe42) => ppe42.write_start(testcase, info),
        }
    }

    fn trace_pc(&mut self, instruction_query: *mut instruction_handle_t) -> Result<TraceEntry> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.trace_pc(instruction_query),
            Architecture::I386(i386) => i386.trace_pc(instruction_query),
            Architecture::Riscv(riscv) => riscv.trace_pc(instruction_query),
            Architecture::Arm(arm) => arm.trace_pc(instruction_query),
            Architecture::Aarch64(aarch64) => aarch64.trace_pc(instruction_query),
            Architecture::Ppe42(ppe42) => ppe42.trace_pc(instruction_query),
        }
    }

    fn trace_cmp(&mut self, instruction_query: *mut instruction_handle_t) -> Result<TraceEntry> {
        match self {
            Architecture::X86_64(x86_64) => x86_64.trace_cmp(instruction_query),
            Architecture::I386(i386) => i386.trace_cmp(instruction_query),
            Architecture::Riscv(riscv) => riscv.trace_cmp(instruction_query),
            Architecture::Arm(arm) => arm.trace_cmp(instruction_query),
            Architecture::Aarch64(aarch64) => aarch64.trace_cmp(instruction_query),
            Architecture::Ppe42(ppe42) => ppe42.trace_cmp(instruction_query),
        }
    }
}
