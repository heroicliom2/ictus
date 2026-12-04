//! The kernel's own tests, on hand-built IR -- kept independent of the
//! frontend deliberately, so the engines' semantics are tested in
//! isolation from parsing/lowering.
//!
//! Every scenario runs on **both** engines (`for_each_engine`), and every
//! expression check runs its operands both as constants and as live
//! signals (`evaluate`). The second matters for the compiled engine: with
//! constant operands Cranelift folds the whole expression while compiling,
//! so only a signal operand tests the machine instructions it actually
//! emits -- including the ones that most need it, like a shift by 64,
//! which the instruction itself gets wrong.

use super::*;
use ictus_ir::{Assign, ClockedProcess, Direction, Expr, Signal, Stmt};

const ENGINES: [Engine; 2] = [Engine::Interpreted, Engine::Compiled];

/// Runs `scenario` on a fresh simulation of `module` on each engine. The
/// engine is printed first, so a failure's captured output says which one
/// failed.
fn for_each_engine(module: &Module, scenario: impl Fn(&mut Simulation)) {
    for engine in ENGINES {
        eprintln!("engine: {engine:?}");
        scenario(&mut Simulation::with_engine(module, engine));
    }
}

/// Evaluates the expression `build` makes from `operands` (value, width),
/// four ways -- each engine, with the operands as literals and as input
/// signals -- asserts all four agree, and returns the answer.
fn evaluate(operands: &[(u64, u32)], build: impl Fn(&[Expr]) -> Expr) -> u64 {
    let literals: Vec<Expr> = operands
        .iter()
        .map(|&(value, width)| Expr::Literal { value, width })
        .collect();

    let mut module = Module {
        name: "evaluate".to_string(),
        ..Default::default()
    };
    let inputs: Vec<Expr> = operands
        .iter()
        .enumerate()
        .map(|(n, &(_, width))| {
            Expr::Ref(module.push_signal(Signal {
                name: format!("in{n}"),
                width,
                direction: Some(Direction::Input),
                depth: None,
            }))
        })
        .collect();
    let constant_out = module.push_signal(Signal {
        name: "constant_out".to_string(),
        width: 64,
        direction: Some(Direction::Output),
        depth: None,
    });
    let signal_out = module.push_signal(Signal {
        name: "signal_out".to_string(),
        width: 64,
        direction: Some(Direction::Output),
        depth: None,
    });
    module.assigns.push(Assign {
        target: constant_out,
        value: build(&literals),
    });
    module.assigns.push(Assign {
        target: signal_out,
        value: build(&inputs),
    });

    let drive: Vec<(String, u64)> = operands
        .iter()
        .enumerate()
        .map(|(n, &(value, _))| (format!("in{n}"), value))
        .collect();
    let drive: Vec<(&str, u64)> = drive.iter().map(|(n, v)| (n.as_str(), *v)).collect();

    let mut answers = Vec::new();
    for engine in ENGINES {
        let mut sim = Simulation::with_engine(&module, engine);
        sim.set_all(&drive);
        answers.push((engine, "constant", sim.get("constant_out")));
        answers.push((engine, "signal", sim.get("signal_out")));
    }
    let first = answers[0].2;
    assert!(
        answers.iter().all(|&(_, _, answer)| answer == first),
        "the engines disagree: {answers:x?}"
    );
    first
}

/// Hand-built IR for the same `counter` module
/// `ictus-frontend-verilog/tests/fixtures/counter.v` lowers to.
fn counter_module() -> Module {
    let mut m = Module {
        name: "counter".to_string(),
        ..Default::default()
    };
    let clk = m.push_signal(Signal {
        name: "clk".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let resetn = m.push_signal(Signal {
        name: "resetn".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let count = m.push_signal(Signal {
        name: "count".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });

    m.clocked_processes.push(ClockedProcess {
        clock: clk,
        body: vec![Stmt::If {
            cond: Expr::Not(Box::new(Expr::Ref(resetn))),
            then_branch: vec![Stmt::NonBlockingAssign {
                target: count,
                target_range: None,
                value: Expr::Literal { value: 0, width: 8 },
            }],
            else_branch: vec![Stmt::NonBlockingAssign {
                target: count,
                target_range: None,
                value: Expr::Add(
                    Box::new(Expr::Ref(count)),
                    Box::new(Expr::Literal { value: 1, width: 8 }),
                ),
            }],
        }],
    });
    m
}

#[test]
fn counts_up_after_reset_deasserts() {
    for_each_engine(&counter_module(), |sim| {
        sim.set("resetn", 0);
        sim.tick();
        assert_eq!(sim.get("count"), 0);

        sim.set("resetn", 1);
        for expected in 1..=5u64 {
            sim.tick();
            assert_eq!(sim.get("count"), expected);
        }
    });
}

#[test]
fn count_wraps_at_8_bit_width() {
    for_each_engine(&counter_module(), |sim| {
        sim.set("resetn", 1);
        for _ in 0..255 {
            sim.tick();
        }
        assert_eq!(sim.get("count"), 255);
        sim.tick();
        assert_eq!(sim.get("count"), 0, "8-bit counter must wrap 255 -> 0");
    });
}

#[test]
fn holds_reset_value_while_resetn_is_low() {
    for_each_engine(&counter_module(), |sim| {
        sim.set("resetn", 1);
        sim.tick();
        sim.tick();
        assert_eq!(sim.get("count"), 2);

        sim.set("resetn", 0);
        sim.tick();
        assert_eq!(sim.get("count"), 0);
    });
}

/// A module with a clock, an 8-bit 2-element array `mem`, and an 8-bit
/// output `out`, for the array tests below to give a body.
fn mem_module(body: impl FnOnce(SignalId, SignalId) -> Vec<Stmt>) -> Module {
    let mut m = Module {
        name: "mem_module".to_string(),
        ..Default::default()
    };
    let clk = m.push_signal(Signal {
        name: "clk".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let mem = m.push_signal(Signal {
        name: "mem".to_string(),
        width: 8,
        direction: None,
        depth: Some(2),
    });
    let out = m.push_signal(Signal {
        name: "out".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });
    m.clocked_processes.push(ClockedProcess {
        clock: clk,
        body: body(mem, out),
    });
    m
}

/// An out-of-range array index reads 0 and drops a write, rather than
/// panicking, wrapping, or clamping onto a *different* element. Both
/// are the deliberate 2-state choices documented on
/// `ictus_ir::Expr::ArrayRead`/`Stmt::ArrayAssign`, and both are
/// covered here rather than differentially: a 4-state reference
/// simulator answers an out-of-range read with 'x', which has no
/// comparable value in this kernel at all.
#[test]
fn out_of_range_array_access_reads_zero_and_drops_the_write() {
    // mem[5] <= 0xAB;  (out of range -- dropped)
    // out   <= mem[5];  (out of range -- reads 0)
    let m = mem_module(|mem, out| {
        vec![
            Stmt::ArrayAssign {
                array: mem,
                index: Expr::Literal { value: 5, width: 8 },
                value: Expr::Literal { value: 0xAB, width: 8 },
            },
            Stmt::NonBlockingAssign {
                target: out,
                target_range: None,
                value: Expr::ArrayRead {
                    array: mem,
                    index: Box::new(Expr::Literal { value: 5, width: 8 }),
                },
            },
        ]
    });

    for_each_engine(&m, |sim| {
        sim.tick();
        assert_eq!(sim.get("out"), 0, "an out-of-range read yields 0");
        // The in-range elements must be untouched -- a dropped write is
        // the point, not a write that landed somewhere else.
        assert_eq!(sim.get_array("mem", 0), 0);
        assert_eq!(sim.get_array("mem", 1), 0);
    });
}

/// The same policy with the index arriving at run time, which is the case
/// the compiled engine has to check with generated code rather than at
/// compile time -- including an index so large it would wrap around to a
/// small one if it were ever multiplied into an address unchecked.
#[test]
fn out_of_range_runtime_array_index_reads_zero_and_drops_the_write() {
    let mut m = mem_module(|_, _| Vec::new());
    let index = m.push_signal(Signal {
        name: "index".to_string(),
        width: 64,
        direction: Some(Direction::Input),
        depth: None,
    });
    let (mem, out) = (1, 2);
    // mem[index] <= 0xAB;  out <= mem[index];
    m.clocked_processes[0].body = vec![
        Stmt::ArrayAssign {
            array: mem,
            index: Expr::Ref(index),
            value: Expr::Literal { value: 0xAB, width: 8 },
        },
        Stmt::NonBlockingAssign {
            target: out,
            target_range: None,
            value: Expr::ArrayRead {
                array: mem,
                index: Box::new(Expr::Ref(index)),
            },
        },
    ];

    for_each_engine(&m, |sim| {
        for bad in [2u64, 5, 1 << 61, u64::MAX] {
            sim.set("index", bad);
            sim.tick();
            sim.tick();
            assert_eq!(sim.get("out"), 0, "index {bad:#x} reads 0");
            assert_eq!(sim.get_array("mem", 0), 0, "index {bad:#x} left mem[0] alone");
            assert_eq!(sim.get_array("mem", 1), 0, "index {bad:#x} left mem[1] alone");
        }
        sim.set("index", 1);
        sim.tick();
        sim.tick();
        assert_eq!(sim.get_array("mem", 1), 0xAB, "an in-range index still writes");
        assert_eq!(sim.get("out"), 0xAB, "and reads");
    });
}

/// An array write takes effect at the commit phase like any other
/// non-blocking assignment, so a read in the *same* tick sees the
/// pre-edge contents -- and the index is read from that same
/// snapshot, not re-evaluated after earlier writes have landed.
#[test]
fn array_write_is_visible_only_after_the_edge() {
    // mem[0] <= 0x42;  out <= mem[0];  -- in that order, in one tick.
    let m = mem_module(|mem, out| {
        vec![
            Stmt::ArrayAssign {
                array: mem,
                index: Expr::Literal { value: 0, width: 8 },
                value: Expr::Literal { value: 0x42, width: 8 },
            },
            Stmt::NonBlockingAssign {
                target: out,
                target_range: None,
                value: Expr::ArrayRead {
                    array: mem,
                    index: Box::new(Expr::Literal { value: 0, width: 8 }),
                },
            },
        ]
    });

    for_each_engine(&m, |sim| {
        sim.tick();
        assert_eq!(sim.get_array("mem", 0), 0x42, "the write landed this edge");
        assert_eq!(
            sim.get("out"),
            0,
            "but the same-edge read saw the pre-edge contents"
        );

        sim.tick();
        assert_eq!(sim.get("out"), 0x42, "and sees it on the next edge");
    });
}

/// `~x` masks its complement to exactly `x`'s own declared width,
/// rather than leaving the high bits of the underlying `u64` set --
/// the reason `BitwiseNot` carries a width at all instead of relying
/// on masking happening later at signal-write time (see its doc
/// comment in `ictus_ir`).
#[test]
fn bitwise_not_masks_to_its_own_width() {
    let answer = evaluate(&[(0b0101, 4)], |x| Expr::BitwiseNot(Box::new(x[0].clone()), 4));
    assert_eq!(answer, 0b1010);
}

/// A shift amount of 64 or more is the case a differential test can't
/// reach (a realistic design's shift-amount signal is only a few bits
/// wide), and the one where the obvious Rust spelling is wrong: a
/// bare `<<`/`>>` panics on shift-overflow, and `wrapping_shl` would
/// silently take the amount modulo 64 -- turning `x << 64` into
/// `x << 0`, i.e. `x` unchanged, when Verilog says every bit is
/// shifted out. The machine's own shift instruction behaves like
/// `wrapping_shl`, which is why the compiled engine needs this too.
#[test]
fn logical_shifts_past_the_word_width_produce_zero() {
    for amount in [64u64, 100, u64::MAX] {
        let operands = [(0xFF, 8), (amount, 64)];
        let shl = evaluate(&operands, |x| {
            Expr::Shl(Box::new(x[0].clone()), Box::new(x[1].clone()))
        });
        let shr = evaluate(&operands, |x| {
            Expr::Shr(Box::new(x[0].clone()), Box::new(x[1].clone()))
        });
        assert_eq!(shl, 0, "0xFF << {amount}");
        assert_eq!(shr, 0, "0xFF >> {amount}");
    }
}

/// An arithmetic right shift past the word width replicates the sign
/// bit across the whole result rather than producing 0 -- shifting a
/// negative value right can never reach 0 in Verilog, however far it
/// goes.
#[test]
fn arithmetic_shift_past_the_word_width_replicates_the_sign_bit() {
    // 8-bit 0x80 is -128; `Signed` extends it across all 64 bits, so
    // an `i64` shift sees a genuinely negative value (see
    // ictus_ir::Expr::AShr's doc comment for why that's the only case
    // the frontend ever builds an AShr for).
    for amount in [64u64, 100, u64::MAX] {
        let shifted = |value: u64| {
            evaluate(&[(value, 8), (amount, 64)], |x| {
                Expr::AShr(
                    Box::new(Expr::Signed(Box::new(x[0].clone()), 8)),
                    Box::new(x[1].clone()),
                )
            })
        };
        assert_eq!(
            mask(shifted(0x80), 8),
            0xFF,
            "-128 >>> {amount} stays all sign bits"
        );
        assert_eq!(shifted(0x7F), 0, "+127 >>> {amount} reaches 0");
    }
}

#[test]
fn reduction_operators_fold_correctly() {
    let reduce = |value: u64, op: fn(Box<Expr>, u32) -> Expr| {
        evaluate(&[(value, 4)], |x| op(Box::new(x[0].clone()), 4))
    };
    let all_ones = 0b1111;
    let has_a_zero = 0b1011;
    let all_zeros = 0b0000;
    let odd_parity = 0b0111; // 3 ones
    let even_parity = 0b0101; // 2 ones

    assert_eq!(reduce(all_ones, Expr::ReduceAnd), 1);
    assert_eq!(reduce(has_a_zero, Expr::ReduceAnd), 0);

    assert_eq!(reduce(all_zeros, Expr::ReduceOr), 0);
    assert_eq!(reduce(all_ones, Expr::ReduceOr), 1);

    assert_eq!(reduce(odd_parity, Expr::ReduceXor), 1);
    assert_eq!(reduce(even_parity, Expr::ReduceXor), 0);
    assert_eq!(reduce(all_zeros, Expr::ReduceXor), 0);

    // Reduction NAND/NOR/XNOR are BitwiseNot(ReduceX(...), 1) at the
    // frontend level -- confirm that composition evaluates correctly
    // here too, not just that the frontend builds the right tree.
    let nand = evaluate(&[(all_ones, 4)], |x| {
        Expr::BitwiseNot(Box::new(Expr::ReduceAnd(Box::new(x[0].clone()), 4)), 1)
    });
    assert_eq!(nand, 0, "NAND of all-ones is 0");
}

/// The reductions read only the operand's own `width` bits, whatever lies
/// above them in the 64-bit word -- here a sign-extended negative value,
/// whose upper bits are all set.
#[test]
fn reductions_ignore_bits_above_their_width() {
    let sign_extended = |op: fn(Box<Expr>, u32) -> Expr| {
        evaluate(&[(0b1000, 4)], |x| {
            op(Box::new(Expr::Signed(Box::new(x[0].clone()), 4)), 4)
        })
    };
    assert_eq!(sign_extended(Expr::ReduceAnd), 0, "&4'b1000 is 0");
    assert_eq!(sign_extended(Expr::ReduceXor), 1, "^4'b1000 is 1");
}

/// Two non-blocking assignments to *disjoint* bit ranges of the same
/// signal, in the same clocked process, must both take effect in the
/// same tick -- a partial write's commit is a read-modify-write against
/// the signal's *current* stored value, not a full-width replace, and
/// this must hold even when more than one partial write to the same
/// signal lands in one tick (decisions.md D14).
#[test]
fn partial_writes_to_disjoint_ranges_combine_in_one_tick() {
    let mut m = Module {
        name: "nibble_pair".to_string(),
        ..Default::default()
    };
    let clk = m.push_signal(Signal {
        name: "clk".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let hi_in = m.push_signal(Signal {
        name: "hi_in".to_string(),
        width: 4,
        direction: Some(Direction::Input),
        depth: None,
    });
    let acc = m.push_signal(Signal {
        name: "acc".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });

    m.clocked_processes.push(ClockedProcess {
        clock: clk,
        body: vec![
            // acc[3:0] <= acc[3:0] + 1;
            Stmt::NonBlockingAssign {
                target: acc,
                target_range: Some((3, 0)),
                value: Expr::Add(
                    Box::new(Expr::Select {
                        base: Box::new(Expr::Ref(acc)),
                        msb: 3,
                        lsb: 0,
                    }),
                    Box::new(Expr::Literal { value: 1, width: 4 }),
                ),
            },
            // acc[7:4] <= hi_in;
            Stmt::NonBlockingAssign {
                target: acc,
                target_range: Some((7, 4)),
                value: Expr::Ref(hi_in),
            },
        ],
    });

    for_each_engine(&m, |sim| {
        sim.set("hi_in", 0xA);
        sim.tick();
        assert_eq!(sim.get("acc"), 0xA1, "hi nibble loaded, lo nibble 0 -> 1");

        sim.set("hi_in", 0xB);
        sim.tick();
        assert_eq!(sim.get("acc"), 0xB2, "hi nibble reloaded, lo nibble 1 -> 2");
    });
}

/// Non-blocking writes to *overlapping* ranges in one tick: the later
/// statement wins where they overlap. In the compiled engine each write
/// has its own slot and the slots are committed in source order -- this is
/// the case that order is for. Which writes run depends on `sel`, so the
/// committed sequence is genuinely the statements that executed; and going
/// back to `sel = 0` at the end checks that a slot written on one edge is
/// cleared rather than applied again on the next.
#[test]
fn overlapping_partial_writes_in_one_tick_apply_in_statement_order() {
    let mut m = Module {
        name: "overlap".to_string(),
        ..Default::default()
    };
    let clk = m.push_signal(Signal {
        name: "clk".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let sel = m.push_signal(Signal {
        name: "sel".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let r = m.push_signal(Signal {
        name: "r".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });
    let write = |range, value| Stmt::NonBlockingAssign {
        target: r,
        target_range: range,
        value: Expr::Literal { value, width: 8 },
    };
    // if (sel) r <= 8'h11; else r[7:0] <= 8'h22;
    // r[5:2] <= 4'hF;
    // if (sel) r[6:1] <= 6'b0;
    m.clocked_processes.push(ClockedProcess {
        clock: clk,
        body: vec![
            Stmt::If {
                cond: Expr::Ref(sel),
                then_branch: vec![write(None, 0x11)],
                else_branch: vec![write(Some((7, 0)), 0x22)],
            },
            write(Some((5, 2)), 0xF),
            Stmt::If {
                cond: Expr::Ref(sel),
                then_branch: vec![write(Some((6, 1)), 0)],
                else_branch: vec![],
            },
        ],
    });

    for_each_engine(&m, |sim| {
        sim.set("sel", 0);
        sim.tick();
        assert_eq!(sim.get("r"), 0x3E, "0x22, then bits 5:2 set");
        sim.set("sel", 1);
        sim.tick();
        assert_eq!(sim.get("r"), 0x01, "0x11, then bits 5:2 set, then bits 6:1 cleared");
        sim.set("sel", 0);
        sim.tick();
        assert_eq!(sim.get("r"), 0x3E, "only this edge's writes, none left over");
    });
}

/// A partial write's range must mask/wrap within its own width, not
/// the whole signal's -- `acc[3:0]` at 0xF must wrap to 0x0 on
/// increment without touching `acc[7:4]`, exactly like real hardware
/// where the RHS is evaluated in the target range's own bit width.
#[test]
fn partial_write_wraps_within_its_own_width_not_the_full_signal() {
    let mut m = Module {
        name: "nibble_wrap".to_string(),
        ..Default::default()
    };
    let clk = m.push_signal(Signal {
        name: "clk".to_string(),
        width: 1,
        direction: Some(Direction::Input),
        depth: None,
    });
    let acc = m.push_signal(Signal {
        name: "acc".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });

    m.clocked_processes.push(ClockedProcess {
        clock: clk,
        body: vec![Stmt::NonBlockingAssign {
            target: acc,
            target_range: Some((3, 0)),
            value: Expr::Add(
                Box::new(Expr::Select {
                    base: Box::new(Expr::Ref(acc)),
                    msb: 3,
                    lsb: 0,
                }),
                Box::new(Expr::Literal { value: 1, width: 4 }),
            ),
        }],
    });

    for_each_engine(&m, |sim| {
        sim.set("acc", 0xFF); // high nibble 0xF, low nibble 0xF
        sim.tick();
        assert_eq!(
            sim.get("acc"),
            0xF0,
            "low nibble must wrap 0xF -> 0x0 without touching the high nibble"
        );
    });
}

/// A positive value (sign bit clear) is unaffected by `$signed` --
/// its bit pattern already reads correctly as either signed or
/// unsigned.
#[test]
fn signed_leaves_a_positive_value_unchanged() {
    // 6-bit 0b011111 = 31, sign bit (bit 5) clear.
    let answer = evaluate(&[(0b011111, 6)], |x| Expr::Signed(Box::new(x[0].clone()), 6));
    assert_eq!(answer, 31);
}

/// A negative value (sign bit set) gets its sign bit replicated
/// upward through every bit above its own declared width -- real
/// two's-complement sign extension, not the implicit zero-extension
/// every other expression gets. `0b100000` is -32 in 6-bit two's
/// complement; sign-extended into (conceptually) a wider context it
/// must read as all-1s above bit 5, e.g. as 12 bits: 0xFE0.
#[test]
fn signed_replicates_the_sign_bit_for_a_negative_value() {
    let extended = evaluate(&[(0b100000, 6)], |x| Expr::Signed(Box::new(x[0].clone()), 6));
    // Masking down to exactly 12 bits (as a commit-time write to a
    // 12-bit target would) must show real sign extension, not a
    // truncated positive number.
    assert_eq!(mask(extended, 12), 0xFE0);
    // And -1 in 6 bits (all 1s) sign-extends to all 1s in 12 bits.
    let all_ones = evaluate(&[(0b111111, 6)], |x| Expr::Signed(Box::new(x[0].clone()), 6));
    assert_eq!(mask(all_ones, 12), 0xFFF);
}

#[test]
fn dynamic_bit_select_reads_correct_bit() {
    // 0b1011_0010: bit0=0, bit1=1, bit3=0, bit4=1, bit7=1.
    for (index, expected) in [(0u64, 0u64), (1, 1), (3, 0), (4, 1), (7, 1)] {
        let answer = evaluate(&[(0b1011_0010, 8), (index, 3)], |x| Expr::DynamicBitSelect {
            base: Box::new(x[0].clone()),
            index: Box::new(x[1].clone()),
        });
        assert_eq!(answer, expected, "bit {index} of 0b1011_0010");
    }
}

/// An index this far out of range has no defined answer in a 2-state
/// kernel (see ictus_ir::Expr::DynamicBitSelect's doc comment) -- the
/// property actually worth guaranteeing is that it returns a value at
/// all rather than panicking, since `>> 64` on a u64 is undefined
/// behavior in Rust and this index is deliberately chosen to be `>= 64`.
/// It must also not be taken modulo 64, which is what the machine's
/// shift instruction does: index 64 would then read bit 0, which is set.
#[test]
fn dynamic_bit_select_out_of_range_index_does_not_panic() {
    for index in [64u64, 100] {
        let answer = evaluate(&[(0xFF, 8), (index, 32)], |x| Expr::DynamicBitSelect {
            base: Box::new(x[0].clone()),
            index: Box::new(x[1].clone()),
        });
        assert_eq!(answer, 0, "bit {index} of 0xFF");
    }
}

/// Every other operator, once each with values that would expose a
/// wrong instruction choice -- an unsigned comparison done signed, an
/// overflow that should wrap, a concatenation part not masked to its
/// width. The interpreter's answers are long established by the
/// differential tests; this pins the compiled engine to them operator by
/// operator, so a mismatch names the operator rather than a design.
#[test]
fn every_operator_agrees_between_engines() {
    let big = u64::MAX - 1;
    let pairs = [(3, 5), (5, 3), (7, 7), (big, 1), (1, big), (0, 0)];
    for (a, b) in pairs {
        let ops: [(&str, fn(Box<Expr>, Box<Expr>) -> Expr); 15] = [
            ("+", Expr::Add),
            ("-", Expr::Sub),
            ("*", Expr::Mul),
            ("&", Expr::And),
            ("|", Expr::Or),
            ("^", Expr::Xor),
            ("==", Expr::Eq),
            ("!=", Expr::Ne),
            ("<", Expr::Lt),
            ("<=", Expr::Le),
            (">", Expr::Gt),
            (">=", Expr::Ge),
            ("signed <", Expr::SignedLt),
            ("&&", Expr::LogicalAnd),
            ("||", Expr::LogicalOr),
        ];
        for (name, op) in ops {
            // `evaluate` itself asserts the engines agree.
            evaluate(&[(a, 64), (b, 64)], |x| op(Box::new(x[0].clone()), Box::new(x[1].clone())));
            eprintln!("{a:#x} {name} {b:#x} agrees");
        }
        evaluate(&[(a, 64)], |x| Expr::Not(Box::new(x[0].clone())));
        evaluate(&[(a, 64), (b, 64), (a ^ b, 64)], |x| Expr::Ternary {
            cond: Box::new(x[0].clone()),
            then_val: Box::new(x[1].clone()),
            else_val: Box::new(x[2].clone()),
        });
    }
    // Unsigned compare of values whose top bit differs: signed would flip it.
    assert_eq!(
        evaluate(&[(1 << 63, 64), (1, 64)], |x| Expr::Gt(
            Box::new(x[0].clone()),
            Box::new(x[1].clone())
        )),
        1
    );
    // Concatenation masks each part to its width: {4'hF, 4'h3} from
    // wider operands.
    assert_eq!(
        evaluate(&[(0xAF, 8), (0x53, 8)], |x| Expr::Concat(vec![
            (x[0].clone(), 4),
            (x[1].clone(), 4)
        ])),
        0xF3
    );
    // Select shifts and masks: bits 11:4 of 0xABCD.
    assert_eq!(
        evaluate(&[(0xABCD, 16)], |x| Expr::Select {
            base: Box::new(x[0].clone()),
            msb: 11,
            lsb: 4
        }),
        0xBC
    );
}

/// Driving an input has to re-settle combinational logic, or a `get`
/// between ticks reads a value computed from the *previous* inputs.
///
/// This is not hypothetical: picorv32's `assign mem_xfer = mem_valid
/// && mem_ready;` reacts to its `mem_ready` input with no clock edge
/// in between, and `set` not settling made the core's whole memory
/// handshake lag by a cycle -- while still producing a plausible
/// trace. See docs/decisions.md D25.
#[test]
fn driving_an_input_resettles_combinational_logic() {
    let mut m = Module {
        name: "comb_module".to_string(),
        ..Default::default()
    };
    let a = m.push_signal(Signal {
        name: "a".to_string(),
        width: 8,
        direction: Some(Direction::Input),
        depth: None,
    });
    let doubled = m.push_signal(Signal {
        name: "doubled".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });
    // assign doubled = a + a;
    m.assigns.push(Assign {
        target: doubled,
        value: Expr::Add(Box::new(Expr::Ref(a)), Box::new(Expr::Ref(a))),
    });

    for_each_engine(&m, |sim| {
        sim.set("a", 5);
        // No tick: a continuous assignment has no edge to wait for, so
        // this must already reflect the value just driven.
        assert_eq!(sim.get("doubled"), 10);

        sim.set("a", 9);
        assert_eq!(sim.get("doubled"), 18);
    });
}

/// Combinational logic settles to a fixpoint, so the order the
/// assignments happen to appear in doesn't change the answer. These
/// are deliberately in *reverse* dependency order: a single pass over
/// them would leave `c` computed from a stale `b`.
#[test]
fn combinational_logic_settles_regardless_of_declaration_order() {
    let mut m = Module {
        name: "reverse_order".to_string(),
        ..Default::default()
    };
    let a = m.push_signal(Signal {
        name: "a".to_string(),
        width: 8,
        direction: Some(Direction::Input),
        depth: None,
    });
    let b = m.push_signal(Signal {
        name: "b".to_string(),
        width: 8,
        direction: None,
        depth: None,
    });
    let c = m.push_signal(Signal {
        name: "c".to_string(),
        width: 8,
        direction: Some(Direction::Output),
        depth: None,
    });

    // assign c = b + 1;  (first, though it depends on the next one)
    m.assigns.push(Assign {
        target: c,
        value: Expr::Add(
            Box::new(Expr::Ref(b)),
            Box::new(Expr::Literal { value: 1, width: 8 }),
        ),
    });
    // assign b = a + 1;
    m.assigns.push(Assign {
        target: b,
        value: Expr::Add(
            Box::new(Expr::Ref(a)),
            Box::new(Expr::Literal { value: 1, width: 8 }),
        ),
    });

    for_each_engine(&m, |sim| {
        sim.set("a", 5);
        assert_eq!(sim.get("b"), 6);
        assert_eq!(sim.get("c"), 7, "c must see the settled b, not a stale one");
    });
}

/// `assign looped = ~looped;` -- a combinational loop.
fn looped_module() -> Module {
    let mut m = Module {
        name: "looped".to_string(),
        ..Default::default()
    };
    let looped = m.push_signal(Signal {
        name: "looped".to_string(),
        width: 1,
        direction: None,
        depth: None,
    });
    m.assigns.push(Assign {
        target: looped,
        value: Expr::BitwiseNot(Box::new(Expr::Ref(looped)), 1),
    });
    m
}

/// A combinational loop has no stable answer, so settling reports it
/// instead of spinning forever or returning a half-settled state.
/// Covered here rather than differentially for the obvious reason: a
/// reference simulator's answer to this is to hang or to oscillate,
/// neither of which is a value to compare against. One test per engine,
/// since the first panic ends a test.
#[test]
#[should_panic(expected = "did not settle after 10000 passes -- these signals are still changing, so one of them depends on itself with no register in between: [\"looped\"]")]
fn a_combinational_loop_is_reported_by_the_interpreter() {
    // Creating the simulation settles, so this is where it gives up.
    let module = looped_module();
    let _sim = Simulation::with_engine(&module, Engine::Interpreted);
}

#[test]
#[should_panic(expected = "did not settle after 10000 passes -- these signals are still changing, so one of them depends on itself with no register in between: [\"looped\"]")]
fn a_combinational_loop_is_reported_by_the_compiled_engine() {
    let module = looped_module();
    let _sim = Simulation::with_engine(&module, Engine::Compiled);
}

/// A simulation can be handed to another thread, as it could before the
/// compiled engine existed -- checked when the tests compile, not when
/// they run. (It is not `Sync`: Cranelift's module, which owns the
/// generated code's memory, can't be shared between threads.)
#[test]
fn a_simulation_can_move_to_another_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Simulation<'static>>();
}
