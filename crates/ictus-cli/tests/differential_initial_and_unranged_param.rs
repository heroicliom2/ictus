//! Differential tests for two things Ictus used to get silently wrong,
//! both found on real designs (tests/differential_open_designs.rs):
//!
//! * `initial` blocks were skipped, so wbuart32's `initial r_setup =
//!   INITIAL_SETUP;` started at 0. They now run once, before the first
//!   edge: blocking writes as they execute, non-blocking ones after every
//!   initial block has run.
//! * a parameter with no range and no type was always 32 bits, so SERV's
//!   `localparam OPCODE_OP = 7'h33;` put 25 extra zeros into the
//!   concatenation it was used in. It now takes its value's width.
//!
//! Each runs a small fixture under Icarus and under both of Ictus's
//! engines, and compares every printed row.

use ictus_kernel::{Engine, Simulation};
use std::path::Path;
use std::process::Command;

fn fixtures() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

/// Runs `testbench` + `design` under Icarus and returns each printed line
/// as numbers. `None` when Icarus isn't installed.
fn icarus_rows(
    name: &str,
    design: &Path,
    testbench: &Path,
    flags: &[&str],
) -> Option<Vec<Vec<u64>>> {
    if Command::new("iverilog").arg("-V").output().is_err() {
        eprintln!("iverilog not found on PATH; skipping differential test");
        return None;
    }
    let out_dir = std::env::temp_dir().join(format!("ictus-differential-{name}"));
    std::fs::create_dir_all(&out_dir).expect("failed to create temp output dir");
    let compiled = out_dir.join("tb.vvp");
    let compile = Command::new("iverilog")
        .args(flags)
        .arg("-o")
        .arg(&compiled)
        .arg(testbench)
        .arg(design)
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
    Some(
        String::from_utf8(run.stdout)
            .expect("vvp output should be UTF-8")
            .lines()
            .map(|line| {
                line.split_whitespace()
                    .map(|f| f.parse::<u64>().expect("a decimal field"))
                    .collect()
            })
            .filter(|row: &Vec<u64>| !row.is_empty())
            .collect(),
    )
}

#[test]
fn initial_blocks_match_icarus_verilog() {
    let design = fixtures().join("initial_test.v");
    let Some(expected) = icarus_rows("initial", &design, &fixtures().join("initial_test_tb.v"), &[])
    else {
        return;
    };
    let module = ictus_frontend_verilog::lower_file(&design).expect("initial_test.v should lower");
    let outputs = ["count", "flag", "doubled", "mem_out"];
    let row = |sim: &Simulation| outputs.iter().map(|n| sim.get(n)).collect::<Vec<_>>();

    for engine in [Engine::Interpreted, Engine::Compiled] {
        let mut sim = Simulation::with_engine(&module, engine);
        sim.set("step", 1);
        let mut rows = vec![row(&sim)];
        for n in 0..6 {
            sim.tick();
            sim.set("step", u64::from(n != 2));
            rows.push(row(&sim));
        }
        assert_eq!(
            expected, rows,
            "Ictus ({engine:?}) and Icarus Verilog disagree on initial_test"
        );
    }
    // Before any edge: count=5 and flag=1 from the initial blocks, and the
    // continuous assign already reflecting count. Then count grows by b=3,
    // which is `a` as it was when `b <= a` ran, not the 9 written after.
    assert_eq!(&expected[0][..3], &[5, 1, 10]);
    assert_eq!(expected[1][0], 8);
}

#[test]
fn unranged_parameters_match_icarus_verilog() {
    let design = fixtures().join("unranged_param_test.v");
    // `-gstrict-expr-width`: by default Icarus sizes an unranged
    // parameter's arithmetic value losslessly -- `4'd3 + 4'd4` comes out
    // 5 bits wide, so the carry survives -- where IEEE 1364's self-
    // determined rule (and so other simulators) make it 4. Ictus follows
    // the standard; this flag makes Icarus follow it too.
    let Some(expected) = icarus_rows(
        "unranged-param",
        &design,
        &fixtures().join("unranged_param_test_tb.v"),
        &["-gstrict-expr-width"],
    ) else {
        return;
    };
    let module =
        ictus_frontend_verilog::lower_file(&design).expect("unranged_param_test.v should lower");
    for engine in [Engine::Interpreted, Engine::Compiled] {
        let mut sim = Simulation::with_engine(&module, engine);
        sim.tick();
        let got = vec![vec![
            sim.get("cat_out"),
            sim.get("wide_out"),
            sim.get("pair_out"),
        ]];
        assert_eq!(
            expected, got,
            "Ictus ({engine:?}) and Icarus Verilog disagree on unranged_param_test"
        );
    }
    // {3'b101, 7'h13, 4'd7, 1'b1, 17'h1}, and {32'd5, 32'd6}, worked by hand.
    let cat = (0b101u64 << 29) | (0x13 << 22) | (7 << 18) | (1 << 17) | 1;
    assert_eq!(expected[0], vec![cat, (5 << 32) | 6, (0x13 << 1) | 1]);
}
