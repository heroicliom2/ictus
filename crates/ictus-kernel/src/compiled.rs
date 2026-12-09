//! The compiled engine: translates the design into native machine code
//! once, when the simulation is created, and from then on runs that code
//! instead of walking the IR.
//!
//! The translation uses Cranelift -- a code generator written in Rust that
//! turns a simple, CPU-independent description of a function into real
//! machine instructions for the computer it's running on, in-process and
//! in milliseconds (the "JIT", just-in-time, model of docs/decisions.md
//! D3). Nothing is written to disk and no external compiler is involved.
//!
//! # What gets generated
//!
//! The design's state lives in three flat buffers of 64-bit words, owned
//! by `Compiled` and passed to every generated function by address:
//!
//! - `values` -- one word per signal, indexed by `SignalId` (the same
//!   layout the interpreter uses). An array signal's own word is unused.
//! - `arrays` -- every array signal's elements, back to back. Where each
//!   array starts is fixed before any code is generated (`Layout`).
//! - `pending` -- one *slot* per non-blocking statement, holding a
//!   written-this-edge flag, the value, and (for an array write) the
//!   index: three words per slot.
//!
//! Every signal's position is a constant baked into the generated code,
//! so reading a signal is one memory load at a fixed offset -- where the
//! interpreter matches on the expression's kind, follows a pointer to its
//! operands, and recurses, every time.
//!
//! The generated functions are:
//!
//! - one **settle** function for all continuous `assign`s, and one per
//!   combinational `always` block -- together, one pass over all
//!   combinational logic. The fixpoint around them (run passes until one
//!   changes nothing) stays in Rust, below, and is the same fixpoint the
//!   interpreter runs (docs/decisions.md D26).
//! - per clocked process, an **edge** function that runs its body -- a
//!   blocking write lands in `values`/`arrays` at once, a non-blocking one
//!   fills its pending slot -- and a **commit** function that applies that
//!   process's filled slots in statement order and clears them.
//!
//! # Why a fixed slot per statement reproduces the interpreter's queue
//!
//! The interpreter appends each non-blocking write to a list as it
//! executes, then applies the list in order. A fixed slot per statement,
//! applied in *source* order, gives the same result because of one
//! property of the IR: **it has no loops** (a `for` loop is unrolled by
//! the frontend, docs/decisions.md D33). So within one clock edge each
//! statement executes at most once, and the statements that do execute
//! run in source order -- an `if` runs its `then` branch or its `else`
//! branch, never both, and never goes back. The order the interpreter's
//! list ends up in is therefore exactly source order with the skipped
//! statements left out, which is what "apply the filled slots in source
//! order" produces. If the IR ever gains a runtime loop, this argument
//! stops holding and the commit scheme has to change with it.
//!
//! # Expressions have no side effects, which licenses two shortcuts
//!
//! Evaluating an expression never writes anything and never fails (an
//! out-of-range array index or bit index reads 0 rather than trapping), so
//! evaluating a part of an expression whose value is then thrown away
//! changes nothing observable. The generated code uses that twice: `?:`
//! evaluates both arms and picks one with a single *select* instruction,
//! and `&&`/`||` evaluate both operands. Each saves a branch, which on a
//! modern CPU usually costs more than the few arithmetic instructions
//! needed to evaluate the arm that isn't used.

use crate::mask;
use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I64, I8};
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_codegen::Context;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{default_libcall_names, Linkage, Module as _};
use ictus_ir::{CaseValue, Expr, Module, SignalId, Stmt};
use std::collections::HashMap;
use std::ops::Range;

/// The one shape every generated function has: it takes the three state
/// buffers and returns nothing, all its effects being writes to them.
type StepFn = unsafe extern "C" fn(values: *mut u64, arrays: *mut u64, pending: *mut u64);

/// Words per pending slot: the written-this-edge flag, the value, and the
/// array index (unused for a scalar write).
const SLOT_WORDS: usize = 3;
const SLOT_FIRED: usize = 0;
const SLOT_VALUE: usize = 1;
const SLOT_INDEX: usize = 2;

pub(crate) struct Compiled<'m> {
    module: &'m Module,
    pub(crate) values: Vec<u64>,
    arrays: Vec<u64>,
    pending: Vec<u64>,
    layout: Layout<'m>,

    settle_fns: Vec<StepFn>,
    edge_fns: Vec<StepFn>,
    commit_fns: Vec<StepFn>,

    /// Every signal, and every array's elements, that combinational logic
    /// can write. A settle pass can change nothing else, so this is all
    /// the fixpoint has to compare between passes -- which matters for an
    /// array written only on a clock edge, such as a large memory, which
    /// would otherwise be copied and compared on every pass for nothing.
    settle_signals: Vec<SignalId>,
    settle_array_ranges: Vec<Range<usize>>,
    /// Scratch space for the fixpoint's before-the-pass copy, kept to
    /// avoid allocating on every pass.
    snapshot: Vec<u64>,

    /// Owns the memory the generated code lives in. An `Option` only so
    /// `drop` can move it out to free that memory.
    jit: Option<JITModule>,
}

/// Where each piece of state lives, decided before any code is generated.
///
/// Statements are held by reference and looked up by address, never as
/// raw pointers: a raw pointer would make `Simulation` impossible to move
/// to another thread, which it could be before this engine existed.
struct Layout<'m> {
    /// Where each array signal's elements start in `arrays`; `None` for a
    /// scalar signal.
    array_offsets: Vec<Option<usize>>,
    array_words: usize,
    /// Each clocked process's non-blocking statements, in source order,
    /// with the pending slot each was given. Source order is the order
    /// they are committed in -- see this module's doc comment.
    process_slots: Vec<Vec<(usize, &'m Stmt)>>,
    /// The same assignment, looked up by the statement's address while
    /// generating the edge functions.
    slot_of: HashMap<usize, usize>,
    slot_count: usize,
}

/// A statement's identity for `Layout::slot_of`: its address, which is
/// stable because the `Module` holding it is borrowed, unmodified, for as
/// long as the layout exists.
fn address(stmt: &Stmt) -> usize {
    stmt as *const Stmt as usize
}

impl<'m> Layout<'m> {
    fn new(module: &'m Module) -> Self {
        let mut array_offsets = Vec::with_capacity(module.signals.len());
        let mut array_words = 0usize;
        for signal in &module.signals {
            match signal.depth {
                Some(depth) => {
                    array_offsets.push(Some(array_words));
                    array_words += depth as usize;
                }
                None => array_offsets.push(None),
            }
        }

        let mut process_slots = Vec::with_capacity(module.clocked_processes.len());
        let mut slot_of = HashMap::new();
        let mut slot_count = 0usize;
        for process in &module.clocked_processes {
            let mut slots = Vec::new();
            for_each_stmt(&process.body, &mut |stmt| {
                if matches!(stmt, Stmt::NonBlockingAssign { .. } | Stmt::ArrayAssign { .. }) {
                    slots.push((slot_count, stmt));
                    slot_of.insert(address(stmt), slot_count);
                    slot_count += 1;
                }
            });
            process_slots.push(slots);
        }

        Self {
            array_offsets,
            array_words,
            process_slots,
            slot_of,
            slot_count,
        }
    }
}

/// Calls `f` on every statement in `stmts`, nested ones included, in
/// source order: a statement before its children, an `if`'s `then` branch
/// before its `else`, and a `case`'s arms in order before its `default`.
fn for_each_stmt<'a>(stmts: &'a [Stmt], f: &mut impl FnMut(&'a Stmt)) {
    for stmt in stmts {
        f(stmt);
        match stmt {
            Stmt::NonBlockingAssign { .. }
            | Stmt::ArrayAssign { .. }
            | Stmt::BlockingAssign { .. }
            | Stmt::BlockingArrayAssign { .. } => {}
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                for_each_stmt(then_branch, f);
                for_each_stmt(else_branch, f);
            }
            Stmt::Case { arms, default, .. } => {
                for arm in arms {
                    for_each_stmt(&arm.body, f);
                }
                for_each_stmt(default, f);
            }
        }
    }
}

impl<'m> Compiled<'m> {
    /// Generates and loads the code for `module`. Every signal and array
    /// element starts at 0; not settled yet -- `Simulation` does that for
    /// both engines.
    pub(crate) fn new(module: &'m Module) -> Self {
        let layout = Layout::new(module);

        // "speed" turns on Cranelift's optimizations (constant folding,
        // removing repeated computations and repeated loads of the same
        // signal). Compiling takes somewhat longer; a simulation runs for
        // far longer than it compiles.
        let builder = JITBuilder::with_flags(&[("opt_level", "speed")], default_libcall_names())
            .unwrap_or_else(|e| panic!("could not configure the code generator: {e}"));
        let mut jit = JITModule::new(builder);
        let pointer_type = jit.target_config().pointer_type();
        assert_eq!(
            pointer_type, I64,
            "the compiled engine needs a 64-bit host; use Engine::Interpreted on this one"
        );

        let mut generator = Generator {
            module,
            layout: &layout,
            jit: &mut jit,
            ctx: Context::new(),
            builder_ctx: FunctionBuilderContext::new(),
        };

        let mut settle_ids = vec![generator.function("settle_assigns", |f| {
            for assign in &module.assigns {
                let value = f.expr(&assign.value);
                f.write_scalar(assign.target, None, value);
            }
        })];
        for (n, process) in module.comb_processes.iter().enumerate() {
            settle_ids.push(generator.function(&format!("comb_{n}"), |f| f.stmts(&process.body)));
        }
        let mut edge_ids = Vec::new();
        let mut commit_ids = Vec::new();
        for (n, process) in module.clocked_processes.iter().enumerate() {
            edge_ids.push(generator.function(&format!("edge_{n}"), |f| f.stmts(&process.body)));
            commit_ids.push(generator.function(&format!("commit_{n}"), |f| {
                let layout = f.layout;
                for &(slot, stmt) in &layout.process_slots[n] {
                    f.commit(slot, stmt);
                }
            }));
        }

        jit.finalize_definitions()
            .unwrap_or_else(|e| panic!("could not load the generated code into memory: {e}"));
        let load = |ids: Vec<cranelift_module::FuncId>| -> Vec<StepFn> {
            ids.into_iter()
                .map(|id| {
                    // SAFETY: every function was generated with exactly
                    // `StepFn`'s signature (three pointer parameters, no
                    // result) in the host's default calling convention,
                    // which is what `extern "C"` names on the host.
                    unsafe { std::mem::transmute::<*const u8, StepFn>(jit.get_finalized_function(id)) }
                })
                .collect()
        };
        let settle_fns = load(settle_ids);
        let edge_fns = load(edge_ids);
        let commit_fns = load(commit_ids);

        let (settle_signals, settle_array_ranges) = settle_write_set(module, &layout);

        Self {
            module,
            values: vec![0; module.signals.len()],
            arrays: vec![0; layout.array_words],
            pending: vec![0; layout.slot_count * SLOT_WORDS],
            layout,
            settle_fns,
            edge_fns,
            commit_fns,
            settle_signals,
            settle_array_ranges,
            snapshot: Vec::new(),
            jit: Some(jit),
        }
    }

    pub(crate) fn array_element(&self, id: SignalId, index: usize) -> Option<u64> {
        let offset = self.layout.array_offsets[id]?;
        let depth = self.module.signals[id].depth? as usize;
        (index < depth).then(|| self.arrays[offset + index])
    }

    /// Runs the `initial` blocks, through the interpreter's own code (see
    /// `interpreter::run_initial` for why): the flat array buffer is
    /// unpacked into the interpreter's one-`Vec`-per-signal shape for the
    /// call and packed back afterwards. This happens once per simulation.
    pub(crate) fn run_initial(&mut self) {
        if self.module.initial_processes.is_empty() {
            return;
        }
        let mut arrays: Vec<Vec<u64>> = self
            .module
            .signals
            .iter()
            .enumerate()
            .map(|(id, signal)| match (self.layout.array_offsets[id], signal.depth) {
                (Some(offset), Some(depth)) => self.arrays[offset..offset + depth as usize].to_vec(),
                _ => Vec::new(),
            })
            .collect();
        crate::interpreter::run_initial(self.module, &mut self.values, &mut arrays);
        for (id, elements) in arrays.iter().enumerate() {
            if let Some(offset) = self.layout.array_offsets[id] {
                self.arrays[offset..offset + elements.len()].copy_from_slice(elements);
            }
        }
    }

    /// Evaluates one rising edge on every clocked process: every process's
    /// body first, then every process's commit, in process order -- the
    /// interpreter's evaluate-everything-then-apply-the-queue, with the
    /// queue's order reproduced as this module's doc comment explains.
    pub(crate) fn tick(&mut self) {
        self.settle_combinational();
        run(&self.edge_fns, &mut self.values, &mut self.arrays, &mut self.pending);
        run(&self.commit_fns, &mut self.values, &mut self.arrays, &mut self.pending);
        self.settle_combinational();
    }

    /// The same fixpoint as the interpreter's `settle_combinational` --
    /// passes until a whole pass changes nothing, compared before against
    /// after rather than write by write -- over generated passes, and
    /// comparing only what a pass can write (`settle_signals`).
    pub(crate) fn settle_combinational(&mut self) {
        for _ in 0..crate::MAX_SETTLE_PASSES {
            self.take_snapshot();
            run(&self.settle_fns, &mut self.values, &mut self.arrays, &mut self.pending);
            if self.matches_snapshot() {
                return;
            }
        }

        self.take_snapshot();
        run(&self.settle_fns, &mut self.values, &mut self.arrays, &mut self.pending);
        let unstable = self
            .settle_signals
            .iter()
            .zip(&self.snapshot)
            .filter(|&(&id, &before)| self.values[id] != before)
            .map(|(&id, _)| id);
        crate::report_unsettled(self.module, unstable);
    }

    fn take_snapshot(&mut self) {
        self.snapshot.clear();
        self.snapshot
            .extend(self.settle_signals.iter().map(|&id| self.values[id]));
        for range in &self.settle_array_ranges {
            self.snapshot.extend_from_slice(&self.arrays[range.clone()]);
        }
    }

    fn matches_snapshot(&self) -> bool {
        let (scalars, elements) = self.snapshot.split_at(self.settle_signals.len());
        let scalars_match = self
            .settle_signals
            .iter()
            .zip(scalars)
            .all(|(&id, &before)| self.values[id] == before);
        let mut elements = elements;
        scalars_match
            && self.settle_array_ranges.iter().all(|range| {
                let (before, rest) = elements.split_at(range.len());
                elements = rest;
                self.arrays[range.clone()] == *before
            })
    }
}

impl Drop for Compiled<'_> {
    fn drop(&mut self) {
        if let Some(jit) = self.jit.take() {
            // SAFETY: the generated code is only ever called through
            // `self`'s function pointers, and `self` is being dropped, so
            // nothing can call into this memory again.
            unsafe { jit.free_memory() };
        }
    }
}

/// Calls each generated function in order on the state buffers.
fn run(fns: &[StepFn], values: &mut [u64], arrays: &mut [u64], pending: &mut [u64]) {
    for f in fns {
        // SAFETY: the generated code reads and writes only inside these
        // three buffers. Every signal offset and slot offset baked into it
        // was computed from the same `Module` and `Layout` the buffers
        // were sized from, and an array index computed at run time is
        // checked against the array's depth before it is used (see
        // `FunctionGen::element_address`'s callers).
        unsafe { f(values.as_mut_ptr(), arrays.as_mut_ptr(), pending.as_mut_ptr()) };
    }
}

/// Every signal (sorted, so a non-convergence report lists them in the
/// same order the interpreter's does) and every array range that
/// continuous assignments and combinational processes can write.
fn settle_write_set(module: &Module, layout: &Layout<'_>) -> (Vec<SignalId>, Vec<Range<usize>>) {
    let mut signals: Vec<SignalId> = module.assigns.iter().map(|a| a.target).collect();
    let mut arrays = Vec::new();
    for process in &module.comb_processes {
        for_each_stmt(&process.body, &mut |stmt| match stmt {
            Stmt::NonBlockingAssign { target, .. } | Stmt::BlockingAssign { target, .. } => {
                signals.push(*target)
            }
            Stmt::ArrayAssign { array, .. } | Stmt::BlockingArrayAssign { array, .. } => {
                arrays.push(*array)
            }
            Stmt::If { .. } | Stmt::Case { .. } => {}
        });
    }
    signals.sort_unstable();
    signals.dedup();
    arrays.sort_unstable();
    arrays.dedup();
    let ranges = arrays
        .into_iter()
        .filter_map(|id| {
            let offset = layout.array_offsets[id]?;
            Some(offset..offset + module.signals[id].depth? as usize)
        })
        .collect();
    (signals, ranges)
}

/// Generates functions into one `JITModule`, reusing its scratch contexts
/// between them.
struct Generator<'a> {
    module: &'a Module,
    layout: &'a Layout<'a>,
    jit: &'a mut JITModule,
    ctx: Context,
    builder_ctx: FunctionBuilderContext,
}

impl Generator<'_> {
    /// Generates one `StepFn`-shaped function whose body `body` emits.
    fn function(
        &mut self,
        name: &str,
        body: impl FnOnce(&mut FunctionGen<'_, '_>),
    ) -> cranelift_module::FuncId {
        self.jit.clear_context(&mut self.ctx);
        for _ in 0..3 {
            self.ctx.func.signature.params.push(AbiParam::new(I64));
        }
        let frontend_config = self.jit.target_config();

        let mut builder = FunctionBuilder::new(&mut self.ctx.func, &mut self.builder_ctx);
        let entry = builder.create_block();
        builder.append_block_params_for_function_params(entry);
        builder.switch_to_block(entry);
        let params = builder.block_params(entry).to_vec();
        let mut f = FunctionGen {
            module: self.module,
            layout: self.layout,
            b: builder,
            values: params[0],
            arrays: params[1],
            pending: params[2],
        };
        body(&mut f);
        f.b.ins().return_(&[]);
        // Blocks are sealed all at once here rather than one by one as
        // their predecessors become known. That bookkeeping exists for
        // variables Cranelift has to carry from block to block, and there
        // are none: every value lives in memory.
        f.b.seal_all_blocks();
        f.b.finalize(frontend_config);

        let id = self
            .jit
            .declare_function(name, Linkage::Local, &self.ctx.func.signature)
            .unwrap_or_else(|e| panic!("could not declare generated function {name}: {e}"));
        self.jit.define_function(id, &mut self.ctx).unwrap_or_else(|e| {
            panic!(
                "Cranelift rejected the code generated for {name} -- a bug in ictus-kernel's \
                 code generator, not in the design: {e:?}"
            )
        });
        id
    }
}

/// Emits the body of one generated function.
struct FunctionGen<'a, 'b> {
    module: &'a Module,
    layout: &'a Layout<'a>,
    b: FunctionBuilder<'b>,
    values: Value,
    arrays: Value,
    pending: Value,
}

/// Every access is to an in-bounds, 8-byte-aligned word of one of the
/// state buffers (see `run`'s safety comment), which is what `trusted`
/// tells Cranelift: it may assume the access is aligned and can't fault.
fn flags() -> MemFlagsData {
    MemFlagsData::trusted()
}

/// The byte offset of `word` of pending slot `slot`.
fn pending_word(slot: usize, word: usize) -> i32 {
    word_offset(slot * SLOT_WORDS + word)
}

/// The byte offset of word `index`, in the form a load or store takes.
fn word_offset(index: usize) -> i32 {
    index
        .checked_mul(8)
        .and_then(|bytes| i32::try_from(bytes).ok())
        .expect("design state is too large for the compiled engine's 32-bit offsets")
}

impl FunctionGen<'_, '_> {
    fn konst(&mut self, value: u64) -> Value {
        self.b.ins().iconst(I64, value as i64)
    }

    /// A comparison's result (one byte, 0 or 1) widened to a 64-bit value.
    fn widen(&mut self, flag: Value) -> Value {
        self.b.ins().uextend(I64, flag)
    }

    fn compare(&mut self, cc: IntCC, lhs: Value, rhs: Value) -> Value {
        let flag = self.b.ins().icmp(cc, lhs, rhs);
        self.widen(flag)
    }

    fn is_nonzero(&mut self, value: Value) -> Value {
        let zero = self.konst(0);
        self.b.ins().icmp(IntCC::NotEqual, value, zero)
    }

    /// Keeps the low `width` bits -- `crate::mask`, as generated code.
    fn mask(&mut self, value: Value, width: u32) -> Value {
        if width >= 64 {
            value
        } else {
            let bits = self.konst(mask(u64::MAX, width));
            self.b.ins().band(value, bits)
        }
    }

    fn load_value(&mut self, id: SignalId) -> Value {
        self.b.ins().load(I64, flags(), self.values, word_offset(id))
    }

    fn store_value(&mut self, id: SignalId, value: Value) {
        self.b.ins().store(flags(), value, self.values, word_offset(id));
    }

    /// The address of element `index` of `array` relative to which a load
    /// or store at `word_offset(offset)` reaches the element, and whether
    /// `index` is in range. `index` is replaced by 0 when it isn't, so the
    /// address is always inside the array whatever the caller does with
    /// it -- and `None` for an array with no elements, which has no
    /// in-bounds address at all.
    fn element_address(&mut self, array: SignalId, index: Value) -> Option<(Value, Value, i32)> {
        let offset = self.layout.array_offsets[array]
            .expect("an array access always names an array signal");
        let depth = self.module.signals[array]
            .depth
            .expect("an array access always names an array signal");
        if depth == 0 {
            return None;
        }
        let depth = self.konst(u64::from(depth));
        let in_range = self.b.ins().icmp(IntCC::UnsignedLessThan, index, depth);
        let zero = self.konst(0);
        let safe_index = self.b.ins().select(in_range, index, zero);
        let three = self.konst(3);
        let byte_index = self.b.ins().ishl(safe_index, three);
        let address = self.b.ins().iadd(self.arrays, byte_index);
        Some((address, in_range, word_offset(offset)))
    }

    fn expr(&mut self, expr: &Expr) -> Value {
        match expr {
            Expr::Literal { value, .. } => self.konst(*value),
            Expr::Ref(id) => self.load_value(*id),
            // Out of range reads 0, as in the interpreter: the load goes
            // to element 0 instead, and its value is discarded.
            Expr::ArrayRead { array, index } => {
                let index = self.expr(index);
                match self.element_address(*array, index) {
                    Some((address, in_range, offset)) => {
                        let element = self.b.ins().load(I64, flags(), address, offset);
                        let zero = self.konst(0);
                        self.b.ins().select(in_range, element, zero)
                    }
                    None => self.konst(0),
                }
            }
            Expr::Not(inner) => {
                let value = self.expr(inner);
                let zero = self.konst(0);
                self.compare(IntCC::Equal, value, zero)
            }
            Expr::BitwiseNot(inner, width) => {
                let value = self.expr(inner);
                let inverted = self.b.ins().bnot(value);
                self.mask(inverted, *width)
            }
            Expr::ReduceAnd(inner, width) => {
                let value = self.expr(inner);
                let value = self.mask(value, *width);
                let all_ones = self.konst(mask(u64::MAX, *width));
                self.compare(IntCC::Equal, value, all_ones)
            }
            Expr::ReduceOr(inner, width) => {
                let value = self.expr(inner);
                let value = self.mask(value, *width);
                let zero = self.konst(0);
                self.compare(IntCC::NotEqual, value, zero)
            }
            Expr::ReduceXor(inner, width) => {
                let value = self.expr(inner);
                let value = self.mask(value, *width);
                let ones = self.b.ins().popcnt(value);
                let one = self.konst(1);
                self.b.ins().band(ones, one)
            }
            Expr::Add(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().iadd(l, r)),
            Expr::Sub(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().isub(l, r)),
            Expr::Mul(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().imul(l, r)),
            Expr::And(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().band(l, r)),
            Expr::Or(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().bor(l, r)),
            Expr::Xor(lhs, rhs) => self.binary(lhs, rhs, |b, l, r| b.ins().bxor(l, r)),
            // The machine's shift instructions take the amount modulo 64,
            // so `x << 64` would leave `x` unchanged. Verilog shifts every
            // bit out, so an amount of 64 or more is selected to 0.
            Expr::Shl(lhs, rhs) => {
                let value = self.expr(lhs);
                let amount = self.expr(rhs);
                let shifted = self.b.ins().ishl(value, amount);
                self.zero_unless_below_64(amount, shifted)
            }
            Expr::Shr(lhs, rhs) => {
                let value = self.expr(lhs);
                let amount = self.expr(rhs);
                let shifted = self.b.ins().ushr(value, amount);
                self.zero_unless_below_64(amount, shifted)
            }
            // Clamped to 63, as in the interpreter: by then every bit is a
            // copy of the sign bit, so a larger amount means the same.
            Expr::AShr(lhs, rhs) => {
                let value = self.expr(lhs);
                let amount = self.expr(rhs);
                let max = self.konst(63);
                let amount = self.b.ins().umin(amount, max);
                self.b.ins().sshr(value, amount)
            }
            Expr::Eq(lhs, rhs) => self.comparison(IntCC::Equal, lhs, rhs),
            Expr::Ne(lhs, rhs) => self.comparison(IntCC::NotEqual, lhs, rhs),
            Expr::Lt(lhs, rhs) => self.comparison(IntCC::UnsignedLessThan, lhs, rhs),
            Expr::Le(lhs, rhs) => self.comparison(IntCC::UnsignedLessThanOrEqual, lhs, rhs),
            Expr::Gt(lhs, rhs) => self.comparison(IntCC::UnsignedGreaterThan, lhs, rhs),
            Expr::Ge(lhs, rhs) => self.comparison(IntCC::UnsignedGreaterThanOrEqual, lhs, rhs),
            // Both operands arrive sign-extended across all 64 bits (see
            // `ictus_ir::Expr::SignedLt`), so a 64-bit signed comparison
            // reads their real signs.
            Expr::SignedLt(lhs, rhs) => self.comparison(IntCC::SignedLessThan, lhs, rhs),
            Expr::LogicalAnd(lhs, rhs) => {
                let lhs = self.expr(lhs);
                let rhs = self.expr(rhs);
                let lhs = self.is_nonzero(lhs);
                let rhs = self.is_nonzero(rhs);
                let both = self.b.ins().band(lhs, rhs);
                self.widen(both)
            }
            Expr::LogicalOr(lhs, rhs) => {
                let lhs = self.expr(lhs);
                let rhs = self.expr(rhs);
                let lhs = self.is_nonzero(lhs);
                let rhs = self.is_nonzero(rhs);
                let either = self.b.ins().bor(lhs, rhs);
                self.widen(either)
            }
            Expr::Select { base, msb, lsb } => {
                let value = self.expr(base);
                let width = msb - lsb + 1;
                if *lsb >= 64 {
                    return self.konst(0);
                }
                let lsb = self.konst(u64::from(*lsb));
                let shifted = self.b.ins().ushr(value, lsb);
                self.mask(shifted, width)
            }
            Expr::Concat(parts) => {
                let mut result = self.konst(0);
                for (part, width) in parts {
                    let value = self.expr(part);
                    let value = self.mask(value, *width);
                    result = if *width >= 64 {
                        // Every earlier part is shifted out entirely.
                        value
                    } else {
                        let width = self.konst(u64::from(*width));
                        let shifted = self.b.ins().ishl(result, width);
                        self.b.ins().bor(shifted, value)
                    };
                }
                result
            }
            Expr::DynamicBitSelect { base, index } => {
                let value = self.expr(base);
                let index = self.expr(index);
                let shifted = self.b.ins().ushr(value, index);
                let one = self.konst(1);
                let bit = self.b.ins().band(shifted, one);
                self.zero_unless_below_64(index, bit)
            }
            Expr::Ternary {
                cond,
                then_val,
                else_val,
            } => {
                let cond = self.expr(cond);
                let then_val = self.expr(then_val);
                let else_val = self.expr(else_val);
                self.b.ins().select(cond, then_val, else_val)
            }
            // Shifting the value's sign bit up to bit 63 and arithmetically
            // back down copies it into every bit above `width` -- the
            // interpreter's mask-then-fill, in two instructions.
            Expr::Signed(inner, width) => {
                let value = self.expr(inner);
                if *width == 0 || *width >= 64 {
                    value
                } else {
                    let spare = self.konst(u64::from(64 - *width));
                    let raised = self.b.ins().ishl(value, spare);
                    self.b.ins().sshr(raised, spare)
                }
            }
        }
    }

    fn binary(
        &mut self,
        lhs: &Expr,
        rhs: &Expr,
        op: impl FnOnce(&mut FunctionBuilder<'_>, Value, Value) -> Value,
    ) -> Value {
        let lhs = self.expr(lhs);
        let rhs = self.expr(rhs);
        op(&mut self.b, lhs, rhs)
    }

    fn comparison(&mut self, cc: IntCC, lhs: &Expr, rhs: &Expr) -> Value {
        let lhs = self.expr(lhs);
        let rhs = self.expr(rhs);
        self.compare(cc, lhs, rhs)
    }

    fn zero_unless_below_64(&mut self, amount: Value, result: Value) -> Value {
        let limit = self.konst(64);
        let in_range = self.b.ins().icmp(IntCC::UnsignedLessThan, amount, limit);
        let zero = self.konst(0);
        self.b.ins().select(in_range, result, zero)
    }

    fn stmts(&mut self, stmts: &[Stmt]) {
        for stmt in stmts {
            self.stmt(stmt);
        }
    }

    fn stmt(&mut self, stmt: &Stmt) {
        match stmt {
            // Non-blocking: fill this statement's slot; `commit` applies it
            // once every process has run.
            Stmt::NonBlockingAssign { value, .. } => {
                let slot = self.slot(stmt);
                let value = self.expr(value);
                self.fill_slot(slot, value, None);
            }
            Stmt::ArrayAssign { index, value, .. } => {
                let slot = self.slot(stmt);
                let index = self.expr(index);
                let value = self.expr(value);
                self.fill_slot(slot, value, Some(index));
            }
            // Blocking: written right here, so later statements see it.
            Stmt::BlockingAssign {
                target,
                target_range,
                value,
            } => {
                let value = self.expr(value);
                self.write_scalar(*target, *target_range, value);
            }
            Stmt::BlockingArrayAssign {
                array,
                index,
                value,
            } => {
                let index = self.expr(index);
                let value = self.expr(value);
                self.write_element(*array, index, value);
            }
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => {
                let cond = self.expr(cond);
                let then_block = self.b.create_block();
                let else_block = self.b.create_block();
                let done = self.b.create_block();
                self.b.ins().brif(cond, then_block, &[], else_block, &[]);
                self.b.switch_to_block(then_block);
                self.stmts(then_branch);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(else_block);
                self.stmts(else_branch);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(done);
            }
            // Arms are tried in order and the first match runs, as in the
            // interpreter: each arm tests its values and either runs its
            // body or falls through to the next arm's test.
            Stmt::Case {
                selector,
                arms,
                default,
            } => {
                let selector = self.expr(selector);
                let done = self.b.create_block();
                for arm in arms {
                    let mut matched = self.b.ins().iconst(I8, 0);
                    for value in &arm.values {
                        let this = match value {
                            CaseValue::Exact(expr) => {
                                let value = self.expr(expr);
                                self.b.ins().icmp(IntCC::Equal, selector, value)
                            }
                            CaseValue::Wildcard { value, care_mask } => {
                                let value = self.konst(*value);
                                let care = self.konst(*care_mask);
                                let differing = self.b.ins().bxor(selector, value);
                                let cared = self.b.ins().band(differing, care);
                                let zero = self.konst(0);
                                self.b.ins().icmp(IntCC::Equal, cared, zero)
                            }
                        };
                        matched = self.b.ins().bor(matched, this);
                    }
                    let body = self.b.create_block();
                    let next = self.b.create_block();
                    self.b.ins().brif(matched, body, &[], next, &[]);
                    self.b.switch_to_block(body);
                    self.stmts(&arm.body);
                    self.b.ins().jump(done, &[]);
                    self.b.switch_to_block(next);
                }
                self.stmts(default);
                self.b.ins().jump(done, &[]);
                self.b.switch_to_block(done);
            }
        }
    }

    fn slot(&self, stmt: &Stmt) -> usize {
        *self.layout.slot_of.get(&address(stmt)).expect(
            "every non-blocking statement is in a clocked process, which `Layout` gave a slot \
             -- the frontend rejects `<=` in a combinational block",
        )
    }

    fn fill_slot(&mut self, slot: usize, value: Value, index: Option<Value>) {
        let value_offset = pending_word(slot, SLOT_VALUE);
        self.b.ins().store(flags(), value, self.pending, value_offset);
        if let Some(index) = index {
            let index_offset = pending_word(slot, SLOT_INDEX);
            self.b.ins().store(flags(), index, self.pending, index_offset);
        }
        let one = self.konst(1);
        let fired_offset = pending_word(slot, SLOT_FIRED);
        self.b.ins().store(flags(), one, self.pending, fired_offset);
    }

    /// Applies one slot if its statement ran this edge, and clears it.
    fn commit(&mut self, slot: usize, stmt: &Stmt) {
        let fired_offset = pending_word(slot, SLOT_FIRED);
        let fired = self.b.ins().load(I64, flags(), self.pending, fired_offset);
        let apply = self.b.create_block();
        let done = self.b.create_block();
        self.b.ins().brif(fired, apply, &[], done, &[]);

        self.b.switch_to_block(apply);
        let zero = self.konst(0);
        self.b.ins().store(flags(), zero, self.pending, fired_offset);
        let value_offset = pending_word(slot, SLOT_VALUE);
        let value = self.b.ins().load(I64, flags(), self.pending, value_offset);
        match stmt {
            Stmt::NonBlockingAssign {
                target,
                target_range,
                ..
            } => self.write_scalar(*target, *target_range, value),
            Stmt::ArrayAssign { array, .. } => {
                let index_offset = pending_word(slot, SLOT_INDEX);
                let index = self.b.ins().load(I64, flags(), self.pending, index_offset);
                self.write_element(*array, index, value);
            }
            _ => unreachable!("only non-blocking statements are given slots"),
        }
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }

    /// The interpreter's `apply_write` for a scalar target: replace the
    /// whole signal, or read-modify-write a constant bit range of it,
    /// masked to the signal's width either way.
    fn write_scalar(&mut self, target: SignalId, range: Option<(u32, u32)>, value: Value) {
        let width = self.module.signals[target].width;
        let result = match range {
            None => value,
            Some((msb, lsb)) => {
                let range_width = msb - lsb + 1;
                let clear = mask(u64::MAX, range_width).checked_shl(lsb).unwrap_or(0);
                let current = self.load_value(target);
                let keep = self.konst(!clear);
                let kept = self.b.ins().band(current, keep);
                let new_bits = if lsb >= 64 {
                    self.konst(0)
                } else {
                    let value = self.mask(value, range_width);
                    let lsb = self.konst(u64::from(lsb));
                    self.b.ins().ishl(value, lsb)
                };
                self.b.ins().bor(kept, new_bits)
            }
        };
        let result = self.mask(result, width);
        self.store_value(target, result);
    }

    /// Writes one array element, or nothing at all when `index` is out of
    /// range -- the interpreter's dropped write.
    fn write_element(&mut self, array: SignalId, index: Value, value: Value) {
        let Some((address, in_range, offset)) = self.element_address(array, index) else {
            return;
        };
        let width = self.module.signals[array].width;
        let value = self.mask(value, width);
        let store = self.b.create_block();
        let done = self.b.create_block();
        self.b.ins().brif(in_range, store, &[], done, &[]);
        self.b.switch_to_block(store);
        self.b.ins().store(flags(), value, address, offset);
        self.b.ins().jump(done, &[]);
        self.b.switch_to_block(done);
    }
}
