//! The interpreted engine: walks the IR directly, statement by statement
//! and expression by expression, every time it runs.
//!
//! This was the whole kernel until the compiled engine (`compiled.rs`)
//! existed, and it stays as the *reference* for that engine rather than
//! being retired: it is short enough to read and check against the IR's
//! doc comments line by line, which machine code generation is not, and
//! when the two disagree on a design, which one is wrong is a much easier
//! question than "which of the frontend, the semantics or the code
//! generator is wrong" (docs/decisions.md D12, D35). Select it with
//! `Simulation::with_engine(module, Engine::Interpreted)`.
//!
//! The semantics are documented on `crate`'s doc comment, since both
//! engines implement the same ones; what's here is how this engine does
//! it.

use crate::mask;
use ictus_ir::{Expr, Module, SignalId, Stmt};

pub(crate) struct Interpreter<'m> {
    module: &'m Module,
    pub(crate) values: Vec<u64>,
    /// Array signals' contents, indexed by the same `SignalId` as
    /// `values` -- an empty `Vec` for every scalar signal, so the index
    /// spaces line up and a lookup stays O(1) without a map. Kept as a
    /// side table rather than packed into `values` deliberately: it leaves
    /// scalar access (by far the common case) exactly as it was. The
    /// compiled engine lays arrays out differently (one flat buffer), which
    /// is fine: the storage layout is each engine's own business, and only
    /// `Simulation`'s accessors are shared.
    arrays: Vec<Vec<u64>>,
}

impl<'m> Interpreter<'m> {
    /// Every signal and array element starts at 0. Not settled yet --
    /// `Simulation` does that for both engines.
    pub(crate) fn new(module: &'m Module) -> Self {
        let arrays = module
            .signals
            .iter()
            .map(|signal| match signal.depth {
                Some(depth) => vec![0; depth as usize],
                None => Vec::new(),
            })
            .collect();
        Self {
            module,
            values: vec![0; module.signals.len()],
            arrays,
        }
    }

    pub(crate) fn array_element(&self, id: SignalId, index: usize) -> Option<u64> {
        self.arrays[id].get(index).copied()
    }

    pub(crate) fn run_initial(&mut self) {
        run_initial(self.module, &mut self.values, &mut self.arrays);
    }

    /// Evaluates one rising edge on every clocked process in the module.
    pub(crate) fn tick(&mut self) {
        self.settle_combinational();

        // `module` is copied out of `self` first so the loop below can
        // borrow `self.values`/`self.arrays` mutably: a *blocking*
        // assignment inside a process writes them as it goes, so
        // evaluation can't hold `self` immutably the way it did when
        // every write was deferred.
        let module = self.module;
        let mut updates = Vec::new();
        for process in &module.clocked_processes {
            eval_stmts(
                &process.body,
                module,
                &mut self.values,
                &mut self.arrays,
                &mut updates,
            );
        }
        // Applied in order via direct mutation, not staged in a separate
        // map: every *non-blocking* RHS above was already evaluated before
        // this loop starts, so a later partial write to the same signal
        // correctly builds on an earlier one from this same tick (matching
        // real hardware, where multiple non-blocking writes to the same
        // bits in one process is "last write wins" and writes to disjoint
        // bit ranges combine).
        //
        // This is Verilog's own two-region ordering: blocking assignments
        // take effect during statement execution (above), queued
        // non-blocking ones all land afterwards (here).
        for update in updates {
            apply_write(module, &mut self.values, &mut self.arrays, update);
        }

        self.settle_combinational();
    }

    /// Re-evaluates every continuous `assign` and every combinational
    /// `always` block until nothing changes -- a real fixpoint, not one
    /// pass in declaration order. See the crate doc comment for when this
    /// runs and why.
    ///
    /// The fixpoint is what makes evaluation *order* stop mattering. A
    /// single pass is only correct when the source happens to be written
    /// in dependency order, which nothing guarantees and which a
    /// combinational `always` block makes much easier to violate, since
    /// one block can feed another in either direction. Iterating until a
    /// whole pass changes nothing gives the same answer whatever order
    /// they appear in.
    ///
    /// Non-convergence panics rather than looping forever or quietly
    /// returning a half-settled state. A design whose combinational logic
    /// has no stable answer -- `assign x = ~x;` and its less obvious
    /// relatives -- has a real bug, and in a real simulator it shows up as
    /// a hang or an oscillating waveform. Saying so with the iteration
    /// count is more useful than either.
    pub(crate) fn settle_combinational(&mut self) {
        for _ in 0..crate::MAX_SETTLE_PASSES {
            // Convergence is decided by comparing the state before and
            // after a whole pass, *not* by asking each write whether it
            // changed anything.
            //
            // That distinction is the whole ballgame, and it isn't
            // obvious. Combinational Verilog's dominant idiom is
            // "assign a default, then override it":
            //
            //     always @* begin
            //         cpuregs_write = 0;
            //         if (...) cpuregs_write = 1;
            //     end
            //
            // Every pass over that block writes the signal twice and can
            // end exactly where it began. A per-write "did this change
            // something" flag is therefore true on every pass forever,
            // and settling never terminates -- which is precisely how
            // this first reported picorv32 as having a combinational
            // loop.
            let before_values = self.values.clone();
            let before_arrays = self.arrays.clone();
            self.settle_pass();
            if self.values == before_values && self.arrays == before_arrays {
                return;
            }
        }

        // Didn't converge. Run one more pass against a snapshot purely to
        // name the signals still moving -- a bare "there is a loop" tells
        // you nothing about where, and this costs one clone on a path
        // that is about to panic anyway.
        let before = self.values.clone();
        self.settle_pass();
        let unstable = (0..self.values.len()).filter(|&id| self.values[id] != before[id]);
        crate::report_unsettled(self.module, unstable);
    }

    /// One pass over all combinational logic: every continuous `assign`,
    /// then every combinational process.
    fn settle_pass(&mut self) {
        for assign in &self.module.assigns {
            let value = eval_expr(&assign.value, &self.values, &self.arrays);
            self.values[assign.target] = mask(value, self.module.signals[assign.target].width);
        }

        // A combinational block's writes are all blocking (the frontend
        // rejects `<=` in one), so they land during evaluation and
        // `updates` stays empty -- it's threaded through only because
        // `eval_stmts` is shared with the clocked path.
        let module = self.module;
        let mut updates = Vec::new();
        for process in &module.comb_processes {
            eval_stmts(
                &process.body,
                module,
                &mut self.values,
                &mut self.arrays,
                &mut updates,
            );
        }
        debug_assert!(
            updates.is_empty(),
            "a combinational process queued a deferred write"
        );
    }
}

/// Runs every `initial` block once, in source order: blocking writes as
/// they execute, then every queued non-blocking write -- time zero's
/// active region, then its NBA region (see `ictus_ir::InitialProcess`).
///
/// A free function over the state rather than a method, so the compiled
/// engine runs initial blocks through this too instead of generating code
/// for something that runs once: there is nothing to win by compiling it,
/// and one definition can't disagree with itself.
pub(crate) fn run_initial(module: &Module, values: &mut [u64], arrays: &mut [Vec<u64>]) {
    let mut updates = Vec::new();
    for process in &module.initial_processes {
        eval_stmts(&process.body, module, values, arrays, &mut updates);
    }
    for update in updates {
        apply_write(module, values, arrays, update);
    }
}

/// One write collected during a tick's evaluation phase, to be applied
/// once every right-hand side (and every array index) has been evaluated
/// against the pre-edge snapshot -- see `tick`'s commit loop.
enum PendingWrite {
    Scalar {
        target: SignalId,
        range: Option<(u32, u32)>,
        value: u64,
    },
    /// The index is stored already-evaluated, not as an expression: it has
    /// to be read from the same pre-edge snapshot as `value`, so
    /// re-evaluating it at commit time (after earlier writes in this same
    /// tick have landed) would be wrong.
    Array {
        array: SignalId,
        index: u64,
        value: u64,
    },
}

/// Performs one write against live state. Shared by both assignment
/// kinds: a blocking assignment calls this the moment it's evaluated, a
/// non-blocking one has it called from `tick`'s commit loop once every
/// right-hand side has been read. The two differ in *when* this runs,
/// never in what it does -- which is why the two `Stmt` variants for them
/// duplicate only field lists, not behavior (see
/// `ictus_ir::Stmt::BlockingAssign`).
fn apply_write(
    module: &Module,
    values: &mut [u64],
    arrays: &mut [Vec<u64>],
    write: PendingWrite,
) {
    match write {
        PendingWrite::Scalar { target, range: None, value } => {
            values[target] = mask(value, module.signals[target].width)
        }
        PendingWrite::Scalar { target, range: Some((msb, lsb)), value } => {
            let width = msb - lsb + 1;
            let clear_mask = mask(u64::MAX, width) << lsb;
            let current = values[target] & !clear_mask;
            let new_bits = (mask(value, width)) << lsb;
            values[target] = mask(current | new_bits, module.signals[target].width);
        }
        // An index past the end of the array drops the write -- there's no
        // element to update, and clamping or wrapping it would corrupt a
        // *different* element, which is worse than doing nothing. See
        // `ictus_ir::Stmt::ArrayAssign`.
        PendingWrite::Array { array, index, value } => {
            let width = module.signals[array].width;
            if let Some(slot) = usize::try_from(index)
                .ok()
                .and_then(|index| arrays[array].get_mut(index))
            {
                *slot = mask(value, width);
            }
        }
    }
}

fn eval_stmts(
    stmts: &[Stmt],
    module: &Module,
    values: &mut [u64],
    arrays: &mut [Vec<u64>],
    updates: &mut Vec<PendingWrite>,
) {
    for stmt in stmts {
        match stmt {
            Stmt::NonBlockingAssign {
                target,
                target_range,
                value,
            } => {
                updates.push(PendingWrite::Scalar {
                    target: *target,
                    range: *target_range,
                    value: eval_expr(value, values, arrays),
                });
            }
            Stmt::ArrayAssign {
                array,
                index,
                value,
            } => {
                updates.push(PendingWrite::Array {
                    array: *array,
                    index: eval_expr(index, values, arrays),
                    value: eval_expr(value, values, arrays),
                });
            }
            // Blocking: evaluated and written right here, so the next
            // statement -- and any later `<=`'s right-hand side -- sees
            // the new value.
            Stmt::BlockingAssign {
                target,
                target_range,
                value,
            } => {
                let write = PendingWrite::Scalar {
                    target: *target,
                    range: *target_range,
                    value: eval_expr(value, values, arrays),
                };
                apply_write(module, values, arrays, write);
            }
            Stmt::BlockingArrayAssign {
                array,
                index,
                value,
            } => {
                let write = PendingWrite::Array {
                    array: *array,
                    index: eval_expr(index, values, arrays),
                    value: eval_expr(value, values, arrays),
                };
                apply_write(module, values, arrays, write);
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let branch = if eval_expr(cond, values, arrays) != 0 {
                    then_branch
                } else {
                    else_branch
                };
                eval_stmts(branch, module, values, arrays, updates);
            }
            Stmt::Case {
                selector,
                arms,
                default,
            } => {
                let selector_value = eval_expr(selector, values, arrays);
                let matched_arm = arms.iter().find(|arm| {
                    arm.values
                        .iter()
                        .any(|v| case_value_matches(v, selector_value, values, arrays))
                });
                match matched_arm {
                    Some(arm) => eval_stmts(&arm.body, module, values, arrays, updates),
                    None => eval_stmts(default, module, values, arrays, updates),
                }
            }
        }
    }
}

fn case_value_matches(
    value: &ictus_ir::CaseValue,
    selector_value: u64,
    values: &[u64],
    arrays: &[Vec<u64>],
) -> bool {
    match value {
        ictus_ir::CaseValue::Exact(expr) => eval_expr(expr, values, arrays) == selector_value,
        ictus_ir::CaseValue::Wildcard { value, care_mask } => {
            (selector_value ^ value) & care_mask == 0
        }
    }
}

pub(crate) fn eval_expr(expr: &Expr, values: &[u64], arrays: &[Vec<u64>]) -> u64 {
    let bool_val = |b: bool| u64::from(b);
    match expr {
        Expr::Literal { value, .. } => *value,
        Expr::Ref(id) => values[*id],
        // An index past the end reads 0 -- see `ictus_ir::Expr::ArrayRead`
        // for why that's the deliberate choice in a 2-state kernel rather
        // than an oversight.
        Expr::ArrayRead { array, index } => {
            let index = eval_expr(index, values, arrays);
            usize::try_from(index)
                .ok()
                .and_then(|index| arrays[*array].get(index))
                .copied()
                .unwrap_or(0)
        }
        // Verilog `!` is logical negation (result is 0 or 1), not a
        // bitwise complement across the operand's width -- that's `~`,
        // handled by `BitwiseNot` below.
        Expr::Not(inner) => bool_val(eval_expr(inner, values, arrays) == 0),
        Expr::BitwiseNot(inner, width) => mask(!eval_expr(inner, values, arrays), *width),
        Expr::ReduceAnd(inner, width) => {
            let value = mask(eval_expr(inner, values, arrays), *width);
            bool_val(value == mask(u64::MAX, *width))
        }
        Expr::ReduceOr(inner, width) => bool_val(mask(eval_expr(inner, values, arrays), *width) != 0),
        Expr::ReduceXor(inner, width) => {
            let value = mask(eval_expr(inner, values, arrays), *width);
            bool_val(value.count_ones() % 2 == 1)
        }
        Expr::Add(lhs, rhs) => eval_expr(lhs, values, arrays).wrapping_add(eval_expr(rhs, values, arrays)),
        Expr::Sub(lhs, rhs) => eval_expr(lhs, values, arrays).wrapping_sub(eval_expr(rhs, values, arrays)),
        Expr::Mul(lhs, rhs) => eval_expr(lhs, values, arrays).wrapping_mul(eval_expr(rhs, values, arrays)),
        // A shift amount of 64 or more shifts every bit out (0), rather
        // than panicking the way a bare `<<`/`>>` on a u64 would or
        // silently taking the amount modulo 64 the way `wrapping_shl`
        // would -- neither of which is what Verilog means.
        Expr::Shl(lhs, rhs) => {
            let value = eval_expr(lhs, values, arrays);
            match u32::try_from(eval_expr(rhs, values, arrays)) {
                Ok(shift) => value.checked_shl(shift).unwrap_or(0),
                Err(_) => 0,
            }
        }
        Expr::Shr(lhs, rhs) => {
            let value = eval_expr(lhs, values, arrays);
            match u32::try_from(eval_expr(rhs, values, arrays)) {
                Ok(shift) => value.checked_shr(shift).unwrap_or(0),
                Err(_) => 0,
            }
        }
        // Correct as a plain `i64` shift only because the frontend only
        // ever builds this with an already-sign-extended `Signed` left
        // operand -- see `ictus_ir::Expr::AShr`'s doc comment. Clamped to
        // 63 rather than guarded at 0: shifting an `i64` right by 63
        // already replicates the sign bit across every bit, so any larger
        // amount means the same thing.
        Expr::AShr(lhs, rhs) => {
            let value = eval_expr(lhs, values, arrays) as i64;
            let shift = u32::try_from(eval_expr(rhs, values, arrays)).unwrap_or(u32::MAX).min(63);
            (value >> shift) as u64
        }
        Expr::And(lhs, rhs) => eval_expr(lhs, values, arrays) & eval_expr(rhs, values, arrays),
        Expr::Or(lhs, rhs) => eval_expr(lhs, values, arrays) | eval_expr(rhs, values, arrays),
        Expr::Xor(lhs, rhs) => eval_expr(lhs, values, arrays) ^ eval_expr(rhs, values, arrays),
        Expr::Eq(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) == eval_expr(rhs, values, arrays)),
        Expr::Ne(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) != eval_expr(rhs, values, arrays)),
        Expr::Lt(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) < eval_expr(rhs, values, arrays)),
        Expr::Le(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) <= eval_expr(rhs, values, arrays)),
        Expr::Gt(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) > eval_expr(rhs, values, arrays)),
        Expr::Ge(lhs, rhs) => bool_val(eval_expr(lhs, values, arrays) >= eval_expr(rhs, values, arrays)),
        // Correct as a plain `i64` comparison only because the frontend
        // only ever builds this with two already-sign-extended `Signed`
        // operands -- see `ictus_ir::Expr::SignedLt`'s doc comment.
        Expr::SignedLt(lhs, rhs) => {
            bool_val((eval_expr(lhs, values, arrays) as i64) < (eval_expr(rhs, values, arrays) as i64))
        }
        Expr::LogicalAnd(lhs, rhs) => {
            bool_val(eval_expr(lhs, values, arrays) != 0 && eval_expr(rhs, values, arrays) != 0)
        }
        Expr::LogicalOr(lhs, rhs) => {
            bool_val(eval_expr(lhs, values, arrays) != 0 || eval_expr(rhs, values, arrays) != 0)
        }
        Expr::Select { base, msb, lsb } => {
            mask(eval_expr(base, values, arrays) >> lsb, msb - lsb + 1)
        }
        Expr::Concat(parts) => {
            let mut result = 0u64;
            for (part, width) in parts {
                result = (result << width) | mask(eval_expr(part, values, arrays), *width);
            }
            result
        }
        Expr::DynamicBitSelect { base, index } => {
            let index = eval_expr(index, values, arrays);
            // A `>= 64` shift on a u64 panics (it's undefined behavior
            // for the underlying shift instruction) -- and any index
            // beyond base's actual width is out of range regardless, so
            // this also covers "in range for u64 but not for the real
            // signal" the same way: 0, not a panic, not a guess.
            if index >= 64 {
                0
            } else {
                (eval_expr(base, values, arrays) >> index) & 1
            }
        }
        Expr::Ternary {
            cond,
            then_val,
            else_val,
        } => {
            if eval_expr(cond, values, arrays) != 0 {
                eval_expr(then_val, values, arrays)
            } else {
                eval_expr(else_val, values, arrays)
            }
        }
        Expr::Signed(inner, width) => {
            let width = *width;
            let value = eval_expr(inner, values, arrays);
            // `width >= 64` (or, defensively, `== 0`) has no room to
            // extend into -- and shifting a u64 by 64 or more is
            // undefined behavior for the underlying shift instruction --
            // so the value is already whatever it is, full stop.
            if width == 0 || width >= 64 {
                value
            } else {
                let value = mask(value, width);
                let sign_bit_set = (value >> (width - 1)) & 1 == 1;
                if sign_bit_set {
                    // Replicate the sign bit into every bit above
                    // `width` -- real two's-complement sign extension.
                    // Everything downstream (Select's own masking, or
                    // the kernel's commit-time write mask) then keeps
                    // only however many of these bits its own narrower
                    // context actually needs.
                    value | (u64::MAX << width)
                } else {
                    value
                }
            }
        }
    }
}
