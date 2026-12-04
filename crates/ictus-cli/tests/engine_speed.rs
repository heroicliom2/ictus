//! How fast each engine runs picorv32 -- a measurement, not a check of
//! correctness (that is `differential_picorv32_isa.rs`'s job, and
//! `engines_agree.rs`'s), so it is `#[ignore]`d and run by hand:
//!
//! ```text
//! cargo test --release -p ictus-cli --test engine_speed -- --ignored --nocapture
//! ```
//!
//! Always `--release`: an unoptimized build of the interpreter, and of
//! Cranelift itself, says little about either.
//!
//! The workload is the 37 rv32ui instruction tests run back to back, each
//! started by holding reset and loading its program into a memory modelled
//! here in Rust -- the same memory `picorv32_isa_tb.v` describes, one wait
//! state and byte strobes included. Unlike the differential tests, this
//! one *drives* the core rather than replaying a recorded trace, so it
//! needs no Icarus run and the timing covers only Ictus. A program that
//! doesn't print its `..OK` fails the run: a fast simulation of the wrong
//! thing is not a result.
//!
//! Reported per engine: the time to create the simulation (for the
//! compiled engine, generating its code), and simulated cycles per second.

use ictus_kernel::{Engine, Simulation};
use std::path::{Path, PathBuf};
use std::time::Instant;

const NOP: u32 = 0x0000_0013;
const PRINT_ADDRESS: u64 = 0x1000_0000;

struct Program {
    name: String,
    image: Vec<u32>,
}

fn load_programs(dir: &Path) -> Vec<Program> {
    let mut paths: Vec<PathBuf> = std::fs::read_dir(dir)
        .expect("the ISA test images should be committed; see bench/isa/build.sh")
        .map(|entry| entry.expect("readable directory entry").path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "hex"))
        .collect();
    paths.sort();
    paths
        .iter()
        .map(|path| Program {
            name: path.file_stem().unwrap().to_str().unwrap().to_string(),
            image: std::fs::read_to_string(path)
                .unwrap()
                .split_whitespace()
                .map(|word| u32::from_str_radix(word, 16).expect("a hex word per line"))
                .collect(),
        })
        .collect()
}

/// Runs one program from reset to its `ebreak` (plus a few cycles, as the
/// testbench does). Returns what it printed and how many cycles it took.
fn run_program(sim: &mut Simulation, program: &Program) -> (String, u64) {
    let mut memory = vec![NOP; 1024];
    memory[..program.image.len()].copy_from_slice(&program.image);
    let mut printed = String::new();
    let (mut ready, mut rdata) = (0u64, 0u64);
    let mut cycles = 0u64;
    let mut after_trap = None;

    // Reset for four edges, as the testbench's `repeat (4) @(posedge clk)`.
    sim.set_all(&[("resetn", 0), ("mem_ready", 0), ("mem_rdata", 0)]);
    loop {
        // The memory's response is computed from the core's outputs before
        // the edge and becomes visible after it -- the testbench's
        // non-blocking `always @(posedge clk)` block.
        let (mut next_ready, mut next_rdata) = (0, rdata);
        if sim.get("mem_valid") == 1 && ready == 0 {
            next_ready = 1;
            let address = sim.get("mem_addr");
            let strobes = sim.get("mem_wstrb");
            let wdata = sim.get("mem_wdata");
            if address == PRINT_ADDRESS {
                if strobes != 0 {
                    printed.push(char::from(wdata as u8));
                }
                next_rdata = 0;
            } else {
                let word = &mut memory[(address as usize >> 2) & 1023];
                next_rdata = u64::from(*word);
                for byte in 0..4 {
                    if strobes >> byte & 1 == 1 {
                        let lane = 0xFFu32 << (8 * byte);
                        *word = (*word & !lane) | (wdata as u32 & lane);
                    }
                }
            }
        }
        sim.tick();
        cycles += 1;
        (ready, rdata) = (next_ready, next_rdata);
        let resetn = u64::from(cycles >= 4);
        sim.set_all(&[("resetn", resetn), ("mem_ready", ready), ("mem_rdata", rdata)]);

        match after_trap {
            None if sim.get("trap") == 1 => after_trap = Some(4),
            Some(0) => break,
            Some(n) => after_trap = Some(n - 1),
            None if cycles >= 20_000 => break,
            None => {}
        }
    }
    (printed, cycles)
}

#[test]
#[ignore = "a measurement; run by hand with --release, see the file's doc comment"]
fn picorv32_cycles_per_second() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let design = root.join("bench/designs/picorv32/picorv32.v");
    let programs = load_programs(&root.join("crates/ictus-cli/tests/fixtures/picorv32_isa"));
    assert_eq!(programs.len(), 37, "expected all 37 rv32ui images");

    let started = Instant::now();
    let module = ictus_frontend_verilog::lower_file(&design).expect("picorv32 should lower");
    println!("lowering picorv32: {:.2?}", started.elapsed());

    // Repeat the suite so each engine runs for long enough to time.
    const ROUNDS: usize = 5;
    let mut rates = Vec::new();
    for engine in [Engine::Interpreted, Engine::Compiled] {
        let started = Instant::now();
        let mut sim = Simulation::with_engine(&module, engine);
        let created = started.elapsed();

        let started = Instant::now();
        let mut cycles = 0;
        for _ in 0..ROUNDS {
            for program in &programs {
                let (printed, taken) = run_program(&mut sim, program);
                assert_eq!(
                    printed,
                    format!("{}..OK\n", program.name),
                    "{engine:?}: {} didn't pass",
                    program.name
                );
                cycles += taken;
            }
        }
        let elapsed = started.elapsed();
        let rate = cycles as f64 / elapsed.as_secs_f64();
        println!(
            "{engine:?}: created in {created:.2?}; {cycles} cycles in {elapsed:.2?} = {:.0} cycles/s",
            rate
        );
        rates.push(rate);
    }
    println!("compiled / interpreted: {:.1}x", rates[1] / rates[0]);
}
