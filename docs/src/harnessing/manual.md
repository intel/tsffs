# Manual Harnessing

If the target software does not provide opportunity for injecting testcases into memory,
for example when testing an application which takes input via a network or other
hardware interface, manual harnessing can be used. This interface simply provides a way
for users to obtain the fuzzing test case directly from the fuzzer and use it in any way
that is appropriate.

Harnessing in this way can be done using the api. Note that the API method still takes
a CPU object. When called, the initial snapshot is still captured in the same way as
with other [closed-box](closed-box.md) harnessing methods.

```python
@testcase = tsffs.iface.fuzz.start_without_buffer(cpu)
```

TSFFS restores the initial snapshot and resumes the simulation by itself after each
execution, so `start_without_buffer` must be called from a callback that the restored
simulation reaches again, such as a magic instruction or breakpoint hap at the start
point. The testcase-dependent setup (writing memory, setting device registers) belongs in
that same callback. Each call returns that execution's testcase: a call that reaches the
start again before the execution ended returns the same testcase. An execution that ends
before `start_without_buffer` was called ran no testcase, and is not reported to the
fuzzer.

```python
import conf
import simics

def on_magic(_data, cpu, number):
    if number == 1:
        testcase = bytes(conf.tsffs.iface.fuzz.start_without_buffer(cpu))
        # Hand the testcase to the target here

simics.SIM_hap_add_callback("Core_Magic_Instruction", on_magic, None)
```

The start, stop and solution methods fail when the simulation is stopped, for example
from the CLI, from a script between two `run` commands, or from a
`Core_Simulation_Stopped` callback: Simics would not stop the simulation for them. To end
an execution when the target reaches an address, call `stop()` from the
`Core_Breakpoint_Memop` hap of a breakpoint on that address, or wait for the breakpoint
in a script-branch (`bp.memory.wait-for -x address = ...`):

```python
bp = simics.SIM_breakpoint(
    cpu.iface.processor_info.get_physical_memory(),
    simics.Sim_Break_Physical,
    simics.Sim_Access_Execute,
    address,
    1,
    simics.Sim_Breakpoint_Simulation,
)
simics.SIM_hap_add_callback_index(
    "Core_Breakpoint_Memop", lambda *_: conf.tsffs.iface.fuzz.stop(), None, bp
)
```
