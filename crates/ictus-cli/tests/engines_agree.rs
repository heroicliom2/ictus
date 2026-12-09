//! The compiled engine against the interpreter, on the *whole* state.
//!
//! Every other differential test compares Ictus against Icarus Verilog on
//! the signals a testbench traces. This one compares Ictus's two engines
//! (ictus_kernel::Engine) against each other, which lets it check far
//! more than a trace can: after every input change and every clock edge,
//! **every signal and every array element** of the design must be equal in
//! both. A disagreement deep inside a design is caught the cycle it
//! happens, not when (or if) it reaches a port -- the lesson of
//! `differential_picorv32.rs`, where every port matched while the core
//! executed nothing.
//!
//! It needs no reference simulator, so the stimulus can be random and
//! there can be lots of it:
//!
//!   * every design in `tests/fixtures` (and every one in the frontend's
//!     own fixtures that lowers -- several are there to be rejected), with
//!     random values on every input;
//!   * picorv32 with most of its options on, fed a random instruction
//!     stream: every fetch returns a randomly generated RV32IMC
//!     instruction (or, sometimes, a random word), every load random
//!     data, and the interrupt and coprocessor inputs random values.
//!
//! The interpreter is the reference here because it's the engine the
//! Icarus differential tests established, and the easier one to check by
//! reading (docs/decisions.md D12, D35). Agreement between the two doesn't
//! make either right -- the Icarus tests do that -- but a disagreement
//! means the compiled engine has a bug the traced ports might never show.

use ictus_ir::{Direction, Module};
use ictus_kernel::{Engine, Simulation};
use std::path::{Path, PathBuf};

/// A small, fixed-seed pseudo-random generator (splitmix64), so a failure
/// reproduces exactly and the test needs no extra dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    /// A value for a `width`-bit input, weighted toward the boundary
    /// values that find bugs -- zero, all ones, one -- over uniformly
    /// random ones, which almost never hit them on a wide input.
    fn value(&mut self, width: u32) -> u64 {
        let all_ones = if width >= 64 { u64::MAX } else { (1u64 << width) - 1 };
        match self.below(8) {
            0 => 0,
            1 => all_ones,
            2 => 1,
            _ => self.next() & all_ones,
        }
    }
}

/// The two engines on one design, driven identically.
struct Lockstep<'m> {
    module: &'m Module,
    name: String,
    reference: Simulation<'m>,
    compiled: Simulation<'m>,
}

impl<'m> Lockstep<'m> {
    fn new(module: &'m Module, name: &str) -> Self {
        let lockstep = Self {
            module,
            name: name.to_string(),
            reference: Simulation::with_engine(module, Engine::Interpreted),
            compiled: Simulation::with_engine(module, Engine::Compiled),
        };
        lockstep.compare("after creation");
        lockstep
    }

    fn set_all(&mut self, values: &[(&str, u64)], when: &str) {
        self.reference.set_all(values);
        self.compiled.set_all(values);
        self.compare(when);
    }

    fn tick(&mut self, when: &str) {
        self.reference.tick();
        self.compiled.tick();
        self.compare(when);
    }

    /// Panics at the first signal or array element the engines disagree
    /// on, naming it.
    fn compare(&self, when: &str) {
        for (id, signal) in self.module.signals.iter().enumerate() {
            let name = signal.name.as_str();
            // A signal wider than 64 bits was split; its chunks are
            // ordinary signals, compared here like any other.
            if self.module.wide_signals.iter().any(|w| w.id == id) {
                continue;
            }
            match signal.depth {
                None => {
                    let (expected, got) = (self.reference.get(name), self.compiled.get(name));
                    assert_eq!(
                        expected, got,
                        "{}, {when}: `{name}` is {got:#x} in the compiled engine but \
                         {expected:#x} in the interpreter",
                        self.name
                    );
                }
                Some(depth) => {
                    for index in 0..depth as usize {
                        let expected = self.reference.get_array(name, index);
                        let got = self.compiled.get_array(name, index);
                        assert_eq!(
                            expected, got,
                            "{}, {when}: `{name}[{index}]` is {got:#x} in the compiled engine \
                             but {expected:#x} in the interpreter",
                            self.name
                        );
                    }
                }
            }
        }
    }
}

/// Random values on every input port of `module` for `steps` cycles. Each
/// cycle drives the inputs (a random subset of them changing) and ticks;
/// one cycle in four drives a second set first, so a combinational block
/// holding state -- an inferred latch -- sees inputs change with no edge
/// in between, which is when `set_all`'s one-instant rule matters.
fn random_run(module: &Module, name: &str, steps: usize, seed: u64) {
    let inputs: Vec<(&str, u32)> = module
        .signals
        .iter()
        .filter(|s| s.direction == Some(Direction::Input) && s.depth.is_none())
        .map(|s| (s.name.as_str(), s.width))
        .collect();
    let mut rng = Rng(seed);
    let mut lockstep = Lockstep::new(module, name);
    let mut current: Vec<u64> = vec![0; inputs.len()];

    for step in 0..steps {
        let drives = if rng.below(4) == 0 { 2 } else { 1 };
        for _ in 0..drives {
            for (value, &(_, width)) in current.iter_mut().zip(&inputs) {
                if rng.below(3) != 0 {
                    *value = rng.value(width);
                }
            }
            let values: Vec<(&str, u64)> = inputs
                .iter()
                .zip(&current)
                .map(|(&(name, _), &value)| (name, value))
                .collect();
            lockstep.set_all(&values, &format!("step {step}, after driving {values:x?}"));
        }
        lockstep.tick(&format!("step {step}, after the clock edge"));
    }
}

fn designs_in(dir: &Path) -> Vec<PathBuf> {
    let mut designs: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("can't list {}: {e}", dir.display()))
        .map(|entry| entry.expect("readable directory entry").path())
        .filter(|path| {
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            name.ends_with(".v") && !name.ends_with("_tb.v")
        })
        .collect();
    designs.sort();
    designs
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .expect("fixture names are plain ASCII")
        .to_string()
}

/// Every design the Icarus differential tests use. All of them must lower
/// -- they're the supported subset by construction.
#[test]
fn every_differential_fixture_agrees_on_random_stimulus() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let designs = designs_in(&dir);
    assert!(designs.len() >= 30, "expected the differential fixtures in {}", dir.display());
    for (n, path) in designs.iter().enumerate() {
        let name = file_name(path);
        let module = ictus_frontend_verilog::lower_file(path)
            .unwrap_or_else(|e| panic!("{name} should lower: {e}"));
        random_run(&module, &name, 300, 0x1C7A5 + n as u64);
    }
}

/// The frontend's fixtures are a different and partly overlapping set:
/// structural tests of the lowered IR, several of them deliberately
/// unsupported constructs the frontend must reject. Every one that lowers
/// is run; the count guards against all of them quietly failing to.
#[test]
fn every_frontend_fixture_that_lowers_agrees_on_random_stimulus() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../ictus-frontend-verilog/tests/fixtures");
    let mut ran = Vec::new();
    for (n, path) in designs_in(&dir).iter().enumerate() {
        let name = file_name(path);
        let Ok(module) = ictus_frontend_verilog::lower_file(path) else {
            continue;
        };
        random_run(&module, &name, 300, 0xF10A7 + n as u64);
        ran.push(name);
    }
    eprintln!("ran {} frontend fixtures: {ran:?}", ran.len());
    assert!(ran.len() >= 30, "only {} frontend fixtures lowered: {ran:?}", ran.len());
}

/// A random RV32IM or RV32C instruction: a real opcode with random
/// register fields and immediates, so the core decodes and executes it
/// rather than trapping on nearly every fetch the way it would on random
/// words. Every so often a random word is returned anyway, to exercise the
/// illegal-instruction path.
fn random_instruction(rng: &mut Rng) -> u64 {
    let rd = rng.below(32);
    let rs1 = rng.below(32);
    let rs2 = rng.below(32);
    let r = |funct7: u64, funct3: u64, opcode: u64| {
        funct7 << 25 | rs2 << 20 | rs1 << 15 | funct3 << 12 | rd << 7 | opcode
    };
    let imm12 = rng.below(1 << 12);
    let i = |funct3: u64, opcode: u64| imm12 << 20 | rs1 << 15 | funct3 << 12 | rd << 7 | opcode;
    let shamt = rng.below(32);
    let upper = rng.below(1 << 20) << 12;
    match rng.below(16) {
        // OP: add/sub/sll/slt/sltu/xor/srl/sra/or/and, and the M extension.
        0..=2 => {
            let funct3 = rng.below(8);
            let funct7 = match rng.below(3) {
                0 => 0x00,
                1 => 0x20,
                _ => 0x01,
            };
            r(funct7, funct3, 0x33)
        }
        // OP-IMM, shifts included.
        3..=4 => match rng.below(4) {
            0 => shamt << 20 | rs1 << 15 | 1 << 12 | rd << 7 | 0x13,
            1 => (0x20 << 25) | shamt << 20 | rs1 << 15 | 5 << 12 | rd << 7 | 0x13,
            _ => i([0, 2, 3, 4, 6, 7][rng.below(6) as usize], 0x13),
        },
        5 => i([0, 1, 2, 4, 5][rng.below(5) as usize], 0x03), // loads
        6 => {
            // stores
            let funct3 = rng.below(3);
            (imm12 >> 5) << 25 | rs2 << 20 | rs1 << 15 | funct3 << 12 | (imm12 & 31) << 7 | 0x23
        }
        7 => {
            // branches, short and forward or backward
            let funct3 = [0, 1, 4, 5, 6, 7][rng.below(6) as usize];
            let offset = rng.below(64) << 1;
            (offset >> 12 & 1) << 31
                | (offset >> 5 & 0x3F) << 25
                | rs2 << 20
                | rs1 << 15
                | funct3 << 12
                | (offset >> 1 & 0xF) << 8
                | (offset >> 11 & 1) << 7
                | 0x63
        }
        8 => upper | rd << 7 | 0x37, // lui
        9 => upper | rd << 7 | 0x17, // auipc
        10 => (rng.below(16) << 1) << 20 | rd << 7 | 0x6F, // jal, short
        11 => i(0, 0x67),            // jalr
        // A pair of compressed instructions in one word.
        12..=13 => rng.below(1 << 16) << 16 | rng.below(1 << 16),
        // picorv32's custom IRQ instructions (opcode 0x0B), and an
        // occasional ebreak/ecall.
        14 => match rng.below(4) {
            0 => 0x0010_0073,
            1 => 0x0000_0073,
            _ => r([0, 1, 2, 3, 4, 5][rng.below(6) as usize], 0, 0x0B),
        },
        _ => rng.next() & 0xFFFF_FFFF,
    }
}

/// picorv32 with nearly everything switched on -- the M extension through
/// its instantiated multiplier and divider, compressed instructions,
/// interrupts, the barrel shifter, the trace port -- runs a random
/// instruction stream. The memory answers every request after a random
/// wait; a trap (from a random illegal instruction, say) is answered by
/// holding reset for a few cycles, so the run keeps executing instead of
/// sitting halted.
#[test]
fn picorv32_agrees_running_a_random_instruction_stream() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let design = root.join("bench/designs/picorv32/picorv32.v");
    let overrides = [
        ("ENABLE_MUL", 1),
        ("ENABLE_DIV", 1),
        ("COMPRESSED_ISA", 1),
        ("ENABLE_IRQ", 1),
        ("ENABLE_TRACE", 1),
        ("BARREL_SHIFTER", 1),
        ("CATCH_MISALIGN", 0),
    ];
    let module = ictus_frontend_verilog::lower_file_with_parameters(&design, &overrides)
        .unwrap_or_else(|e| panic!("picorv32 should lower with {overrides:?}: {e}"));

    let mut rng = Rng(0x0_C0DE);
    let mut lockstep = Lockstep::new(&module, "picorv32");
    let mut reset_cycles: u32 = 4;
    let mut traps = 0;
    let mut retired = 0u64;
    let mut ready = 0;
    let mut rdata = 0;

    const CYCLES: usize = 20_000;
    for cycle in 0..CYCLES {
        // The memory: like the ISA testbench's, a request is answered for
        // exactly one cycle -- but after a random wait rather than a fixed
        // one, and with random contents.
        let valid = lockstep.reference.get("mem_valid");
        let instr = lockstep.reference.get("mem_instr");
        if ready == 1 {
            ready = 0;
        } else if valid == 1 && rng.below(3) != 0 {
            ready = 1;
            rdata = if instr == 1 {
                random_instruction(&mut rng)
            } else {
                rng.value(32)
            };
        }
        if lockstep.reference.get("trap") == 1 && reset_cycles == 0 {
            traps += 1;
            reset_cycles = 3;
        }
        retired += lockstep.reference.get("trace_valid");

        let resetn = u64::from(reset_cycles == 0);
        reset_cycles = reset_cycles.saturating_sub(1);
        let irq = if rng.below(16) == 0 { 1 << rng.below(32) } else { 0 };
        let pcpi_ready = rng.below(4);
        let values = [
            ("resetn", resetn),
            ("mem_ready", ready),
            ("mem_rdata", rdata),
            ("irq", irq),
            ("pcpi_wr", pcpi_ready & 1),
            ("pcpi_rd", rng.value(32)),
            ("pcpi_wait", rng.below(2)),
            ("pcpi_ready", pcpi_ready >> 1 & 1),
        ];
        lockstep.set_all(&values, &format!("cycle {cycle}, after driving the inputs"));
        lockstep.tick(&format!("cycle {cycle}, after the clock edge"));
    }

    // The point is a core that was mostly *running*, not one parked in
    // reset or halted on a trap -- so check it was.
    eprintln!("{CYCLES} cycles: {traps} traps, {retired} trace-port records");
    assert!(
        traps < CYCLES / 20,
        "the core trapped {traps} times in {CYCLES} cycles -- mostly resetting, not executing"
    );
    assert!(
        retired > (CYCLES / 20) as u64,
        "only {retired} trace-port records in {CYCLES} cycles -- the core barely executed"
    );
}
