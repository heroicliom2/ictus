//! Signals wider than 64 bits: split into chunks, and the forms that
//! aren't supported on them rejected by name rather than truncated. The
//! behaviour of the supported forms is checked against Icarus in
//! ictus-cli's differential_wide.rs.

use std::path::PathBuf;

fn lower(name: &str, body: &str) -> Result<ictus_ir::Module, String> {
    let dir = std::env::temp_dir().join("ictus-frontend-wide");
    std::fs::create_dir_all(&dir).unwrap();
    let path: PathBuf = dir.join(format!("{name}.v"));
    std::fs::write(
        &path,
        format!(
            "module {name} (input wire clk, input wire [7:0] a, input wire [7:0] b, \
             output wire [7:0] out);\n{body}\nendmodule\n"
        ),
    )
    .unwrap();
    ictus_frontend_verilog::lower_file(&path)
}

#[test]
fn splits_a_wide_signal_into_named_chunks() {
    let module = lower(
        "wide_split",
        "reg [149:0] r;\nalways @(posedge clk) r <= {r[141:0], a};\nassign out = r[135:128];",
    )
    .expect("should lower");
    let wide = &module.wide_signals[0];
    assert_eq!((wide.name.as_str(), wide.width), ("r", 150));
    let names: Vec<_> = wide
        .chunks
        .iter()
        .map(|&id| (module.signals[id].name.as_str(), module.signals[id].width))
        .collect();
    assert_eq!(
        names,
        [("r[63:0]", 64), ("r[127:64]", 64), ("r[149:128]", 22)]
    );
    // One write per chunk.
    assert_eq!(module.clocked_processes[0].body.len(), 3);
}

fn rejected(name: &str, body: &str, needle: &str) {
    let err = lower(name, body).expect_err("should be rejected");
    assert!(err.contains(needle), "unexpected error: {err}");
}

#[test]
fn rejects_arithmetic_on_a_wide_value() {
    rejected(
        "wide_add",
        "reg [99:0] r;\nalways @(posedge clk) r <= r + 1;\nassign out = r[7:0];",
        "not supported",
    );
}

#[test]
fn rejects_arithmetic_evaluated_into_a_wide_value() {
    // `a + b` into a 100-bit target is a 100-bit addition: the carry out
    // of bit 63 would be needed (not here, but in general).
    rejected(
        "wide_context_add",
        "reg [99:0] r;\nalways @(posedge clk) r <= a - b;\nassign out = r[7:0];",
        "wider than 64 bits",
    );
}

#[test]
fn rejects_an_ordering_comparison_of_wide_values() {
    rejected(
        "wide_lt",
        "reg [99:0] r, s;\nalways @(posedge clk) begin r <= {a, r[99:8]}; s <= {b, s[99:8]}; end\n\
         assign out = {7'h0, r < s};",
        "not supported",
    );
}

#[test]
fn rejects_a_blocking_write_that_reads_its_own_target() {
    rejected(
        "wide_blocking_self",
        "reg [99:0] r;\nalways @(posedge clk) r = {r[35:0], r[99:36]};\nassign out = r[7:0];",
        "reads the signal it writes",
    );
}

#[test]
fn rejects_an_array_of_wide_elements() {
    rejected(
        "wide_array",
        "reg [99:0] m [0:3];\nalways @(posedge clk) m[a[1:0]] <= {92'h0, b};\n\
         assign out = m[0][7:0];",
        "",
    );
}
