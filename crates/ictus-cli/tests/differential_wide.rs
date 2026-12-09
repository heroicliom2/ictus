//! Differential test for signals wider than 64 bits, which the frontend
//! splits into 64-bit chunks (ictus-frontend-verilog's `wide` module,
//! decisions.md D37). They used to be silently truncated to 64 bits.
//!
//! The fixture uses every operator that is supported on wide values --
//! selects, concatenation, `?:`, bitwise operators, reductions, `==`,
//! `!=`, truth tests, a variable bit-select -- with selects and partial
//! writes that straddle a chunk boundary, in clocked, combinational and
//! continuous logic, and compares 60 cycles of random input against
//! Icarus on both engines.

use ictus_kernel::{Engine, Simulation};
use std::path::Path;
use std::process::Command;

#[test]
fn wide_signals_match_icarus_verilog() {
    if Command::new("iverilog").arg("-V").output().is_err() {
        eprintln!("iverilog not found on PATH; skipping differential test");
        return;
    }
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let design = fixtures.join("wide_test.v");
    let testbench = fixtures.join("wide_test_tb.v");

    let out_dir = std::env::temp_dir().join("ictus-differential-wide");
    std::fs::create_dir_all(&out_dir).expect("failed to create temp output dir");
    let compiled = out_dir.join("tb.vvp");
    let compile = Command::new("iverilog")
        .arg("-o")
        .arg(&compiled)
        .arg(&testbench)
        .arg(&design)
        .output()
        .expect("failed to invoke iverilog");
    assert!(
        compile.status.success(),
        "iverilog compile failed:\n{}",
        String::from_utf8_lossy(&compile.stderr)
    );
    let run = Command::new("vvp")
        .arg(&compiled)
        .output()
        .expect("failed to invoke vvp");
    assert!(run.status.success(), "vvp run failed");
    // din, idx, then the outputs.
    let expected: Vec<Vec<u64>> = String::from_utf8(run.stdout)
        .expect("vvp output should be UTF-8")
        .lines()
        .map(|line| {
            line.split_whitespace()
                .map(|f| f.parse().expect("every printed value is defined"))
                .collect::<Vec<u64>>()
        })
        .filter(|row| row.len() == 6)
        .collect();
    assert_eq!(expected.len(), 60, "expected 60 rows from Icarus");

    let module = ictus_frontend_verilog::lower_file(&design).expect("wide_test.v should lower");
    let outputs = ["mid", "top", "flags", "picked"];
    for engine in [Engine::Interpreted, Engine::Compiled] {
        let mut sim = Simulation::with_engine(&module, engine);
        // The testbench's eight cycles of zeros, which clear Icarus's `x`s.
        sim.set_all(&[("din", 0), ("idx", 0)]);
        for _ in 0..8 {
            sim.tick();
        }
        for (n, row) in expected.iter().enumerate() {
            sim.set_all(&[("din", row[0]), ("idx", row[1])]);
            sim.tick();
            let got: Vec<u64> = outputs.iter().map(|name| sim.get(name)).collect();
            assert_eq!(
                &row[2..],
                &got[..],
                "Ictus ({engine:?}) and Icarus Verilog disagree on wide_test at row {n} \
                 ({outputs:?})"
            );
        }
        // The wide register itself is readable too, a word at a time: the
        // last three inputs are its low 96 bits.
        let shreg = sim.get_wide("shreg");
        let last = |k: usize| expected[expected.len() - 1 - k][0];
        assert_eq!(shreg.len(), 4);
        assert_eq!(shreg[0], last(0) | (last(1) << 32));
        assert_eq!(shreg[1] & 0xffff_ffff, last(2));
    }
}
