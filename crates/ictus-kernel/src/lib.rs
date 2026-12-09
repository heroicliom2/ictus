//! Execution engine.
//!
//! Two engines implement the same semantics behind one `Simulation` API:
//!
//! - **Compiled** (`compiled.rs`, the default): translates the design into
//!   native machine code with Cranelift when the `Simulation` is created,
//!   then runs that code -- the execution model docs/architecture.md and
//!   docs/decisions.md D3 describe as the kernel's target.
//! - **Interpreted** (`interpreter.rs`): walks the IR directly, every
//!   cycle. It came first, deliberately (decisions.md D12): it is the
//!   correctness baseline the compiled engine was built against, and it
//!   stays as the reference that engine is checked against (D35).
//!
//! Choose with `Simulation::with_engine`; `Simulation::new` is the
//! compiled engine.
//!
//! Semantics implemented: cycle-based (docs/architecture.md, "Kernel") --
//! `tick()` evaluates one rising edge of every clocked process. Per
//! process, every non-blocking assignment's right-hand side is evaluated
//! against the state as it was *before* this tick, and only then are all
//! the resulting writes committed together -- matching Verilog's
//! non-blocking assignment rule that `<=` reads pre-edge values regardless
//! of statement order within the same clock edge.
//!
//! A *blocking* assignment (`=`) is the other half of that rule, and the
//! one exception to "nothing is written during evaluation": it writes
//! immediately, so the statements after it read the new value, which is
//! what makes it usable as a local variable mid-sequence. The two
//! disciplines run side by side in one pass -- a blocking write mutates
//! state, a non-blocking one is queued, and the queue drains afterwards --
//! which is Verilog's own active-region/NBA-region ordering rather than an
//! approximation of it. Both kinds perform the same write; they differ in
//! *when* it happens and in nothing else (see
//! `ictus_ir::Stmt::BlockingAssign`, decisions.md D23). A write with a
//! `target_range` (`x[7:0] <= v;` -- a constant bit-select/part-select
//! target, see `ictus_ir::Stmt::NonBlockingAssign`) is committed as a
//! read-modify-write against the signal's current stored value rather
//! than a full-width replace, so it leaves the rest of the signal's bits
//! untouched; queued writes are applied in the order their statements ran,
//! so more than one partial write to the same signal in one tick combines
//! correctly (decisions.md D14).
//!
//! Combinational logic -- both `ictus_ir::Assign` (`assign target =
//! value;`) and `ictus_ir::CombProcess` (an `always @*` block) -- is
//! "settled": re-evaluated and written immediately, not deferred like
//! non-blocking assignment. This happens at two points per `tick()`:
//! once *before* clocked processes run (so a clocked process reading a
//! combinationally-derived signal sees it reflect the pre-edge register
//! state, matching real continuous-assignment semantics) and once *after*
//! they commit (so a caller reading state right after `tick()` -- or the
//! *next* `tick()`'s initial settle -- sees combinational logic reflect
//! the registers this edge just updated). Creating a `Simulation` also
//! settles once, so one that's never been ticked still has correct
//! combinational output for its (zeroed) initial state, and so does every
//! `set()`/`set_all()` -- driving an input feeds continuous assignments
//! with no clock edge in between, and leaving that to the caller made a
//! real design's memory handshake lag a cycle while still looking
//! plausible (decisions.md D25). Use `set_all` to drive a group of inputs
//! in one instant: it makes no difference to ordinary combinational logic,
//! but it does to an inferred latch.
//!
//! Settling runs to a **fixpoint**: the whole body of combinational logic
//! is re-evaluated until a complete pass changes nothing. Declaration
//! order therefore doesn't affect the result, which is what makes
//! `always @*` blocks safe to support -- one block can feed another in
//! either direction, and there is no source order that is right for every
//! design. (It replaced a single pass in declaration order, which was
//! correct only when the source happened to be written in dependency
//! order.)
//!
//! Convergence is decided by comparing state before and after a whole
//! pass, **not** by asking each write whether it changed something. That
//! distinction is easy to get wrong and was: combinational Verilog's
//! usual idiom is to assign a default and then override it, so every
//! pass over such a block writes twice and can end where it began,
//! making a per-write "did anything change" flag true forever. See the
//! interpreter's `settle_combinational`.
//!
//! Logic that never converges panics with the names of the signals still
//! moving, rather than spinning or returning half-settled state: a design
//! whose combinational logic has no stable answer has a real bug, and in
//! a conventional simulator it surfaces as a hang or an oscillating
//! waveform.

mod compiled;
mod interpreter;

use compiled::Compiled;
use ictus_ir::{Module, SignalId};
use interpreter::Interpreter;
use std::collections::HashMap;

/// Which engine a `Simulation` runs on. Both give the same answers; they
/// differ in speed and in how easy they are to check by reading. See the
/// crate doc comment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    /// Native machine code generated from the design when the simulation
    /// is created. Much faster per cycle; creating the simulation takes
    /// longer, since that's when the code is generated.
    Compiled,
    /// Walks the design's IR directly every cycle. Slower, but small
    /// enough to check line by line -- the reference the compiled engine
    /// is tested against.
    Interpreted,
}

pub struct Simulation<'m> {
    module: &'m Module,
    /// Signal names to ids, built once. A driver calls `get`/`set` every
    /// cycle, and searching picorv32's few hundred signal names on each
    /// call would cost more than the compiled cycle it's waiting on.
    ids: HashMap<&'m str, SignalId>,
    backend: Backend<'m>,
}

enum Backend<'m> {
    Compiled(Compiled<'m>),
    Interpreted(Interpreter<'m>),
}

impl<'m> Simulation<'m> {
    /// A simulation on the compiled engine.
    pub fn new(module: &'m Module) -> Self {
        Self::with_engine(module, Engine::Compiled)
    }

    pub fn with_engine(module: &'m Module, engine: Engine) -> Self {
        let mut ids = HashMap::with_capacity(module.signals.len());
        for (id, signal) in module.signals.iter().enumerate() {
            // The first of any duplicate name wins, as `Module::signal_id`.
            ids.entry(signal.name.as_str()).or_insert(id);
        }
        let backend = match engine {
            Engine::Compiled => Backend::Compiled(Compiled::new(module)),
            Engine::Interpreted => Backend::Interpreted(Interpreter::new(module)),
        };
        let mut sim = Self {
            module,
            ids,
            backend,
        };
        // `initial` blocks first, then a settle, so combinational logic
        // starts out reflecting the values they gave.
        match &mut sim.backend {
            Backend::Compiled(engine) => engine.run_initial(),
            Backend::Interpreted(engine) => engine.run_initial(),
        }
        sim.settle_combinational();
        sim
    }

    pub fn engine(&self) -> Engine {
        match self.backend {
            Backend::Compiled(_) => Engine::Compiled,
            Backend::Interpreted(_) => Engine::Interpreted,
        }
    }

    fn id(&self, name: &str) -> SignalId {
        if self.wide(name).is_some() {
            panic!(
                "signal '{name}' is wider than 64 bits; read and drive it with \
                 `get_wide`/`set_wide`"
            );
        }
        *self
            .ids
            .get(name)
            .unwrap_or_else(|| panic!("unknown signal '{name}'"))
    }

    fn wide(&self, name: &str) -> Option<&'m ictus_ir::WideSignal> {
        self.module.wide_signals.iter().find(|w| w.name == name)
    }

    fn wide_or_panic(&self, name: &str) -> &'m ictus_ir::WideSignal {
        self.wide(name)
            .unwrap_or_else(|| panic!("'{name}' is not a signal wider than 64 bits"))
    }

    /// Reads a signal wider than 64 bits (see `ictus_ir::WideSignal`), as
    /// 64-bit words, lowest first.
    pub fn get_wide(&self, name: &str) -> Vec<u64> {
        let wide = self.wide_or_panic(name);
        wide.chunks.iter().map(|&id| self.values()[id]).collect()
    }

    /// Drives a signal wider than 64 bits from 64-bit words, lowest first;
    /// missing words are 0. Re-settles combinational logic, as `set` does.
    pub fn set_wide(&mut self, name: &str, words: &[u64]) {
        let wide = self.wide_or_panic(name);
        assert!(
            words.len() <= wide.chunks.len(),
            "{} words given for the {}-bit signal '{name}'",
            words.len(),
            wide.width
        );
        for (k, &id) in wide.chunks.iter().enumerate() {
            let width = self.module.signals[id].width;
            self.values_mut()[id] = mask(words.get(k).copied().unwrap_or(0), width);
        }
        self.settle_combinational();
    }

    fn values(&self) -> &[u64] {
        match &self.backend {
            Backend::Compiled(engine) => &engine.values,
            Backend::Interpreted(engine) => &engine.values,
        }
    }

    fn values_mut(&mut self) -> &mut [u64] {
        match &mut self.backend {
            Backend::Compiled(engine) => &mut engine.values,
            Backend::Interpreted(engine) => &mut engine.values,
        }
    }

    fn settle_combinational(&mut self) {
        match &mut self.backend {
            Backend::Compiled(engine) => engine.settle_combinational(),
            Backend::Interpreted(engine) => engine.settle_combinational(),
        }
    }

    /// Reads one element of an array signal by name, for a test or driver
    /// that needs to look inside one (`sim.get`/`set` address scalars, and
    /// an array has no single value for them to return).
    pub fn get_array(&self, name: &str, index: usize) -> u64 {
        let id = self.id(name);
        let element = match &self.backend {
            Backend::Compiled(engine) => engine.array_element(id, index),
            Backend::Interpreted(engine) => engine.array_element(id, index),
        };
        element.unwrap_or_else(|| panic!("index {index} is out of range for array '{name}'"))
    }

    /// Drives a signal -- normally an input port -- and re-settles
    /// combinational logic so every continuous `assign` that reads it
    /// reflects the new value immediately.
    ///
    /// The re-settle is the whole point, and it is deliberately not left
    /// to the caller. A driven input can feed a continuous `assign`
    /// without any clock edge in between (picorv32's `assign mem_xfer =
    /// mem_valid && mem_ready;` reacts to its `mem_ready` input exactly
    /// this way), so without it a `get` of such a signal between ticks
    /// would return a value computed from the *previous* inputs -- stale,
    /// plausible, and wrong, which is the failure mode this project is
    /// least willing to ship.
    pub fn set(&mut self, name: &str, value: u64) {
        self.set_all(&[(name, value)]);
    }

    /// Drives several signals *in one instant* -- all of them written
    /// before combinational logic re-settles even once.
    ///
    /// For ordinary combinational logic this is indistinguishable from
    /// calling `set` repeatedly: settling is a function of the final
    /// input values, so the intermediate passes wash out. It matters when
    /// a combinational block holds state -- an inferred latch, a block
    /// that doesn't assign its target on every path:
    ///
    /// ```verilog
    /// always @* if (en) held = a;
    /// ```
    ///
    /// Driving `a` and then lowering `en` with a settle in between lets
    /// the latch capture the new `a` before it closes; driving both
    /// together does not. Verilog draws the same distinction, by whether
    /// simulation time advanced between the two assignments -- a
    /// testbench writing both in one instant gets the second behaviour,
    /// which is what this method reproduces.
    ///
    /// So a driver mirroring a testbench that assigns a group of inputs
    /// together should use this rather than a sequence of `set` calls.
    pub fn set_all(&mut self, values: &[(&str, u64)]) {
        for (name, value) in values {
            let id = self.id(name);
            let width = self.module.signals[id].width;
            self.values_mut()[id] = mask(*value, width);
        }
        self.settle_combinational();
    }

    pub fn get(&self, name: &str) -> u64 {
        self.values()[self.id(name)]
    }

    /// Evaluates one rising edge on every clocked process in the module.
    pub fn tick(&mut self) {
        match &mut self.backend {
            Backend::Compiled(engine) => engine.tick(),
            Backend::Interpreted(engine) => engine.tick(),
        }
    }
}

/// How many passes settling may take before it is declared a loop.
/// Generous: this bounds the *dependency depth* of the combinational
/// logic, not its size, since every independent chain settles together.
/// picorv32 converges in a handful.
const MAX_SETTLE_PASSES: usize = 10_000;

/// Ends a settle that didn't converge, naming the signals that were still
/// changing on the last pass (`unstable`, in id order) -- a bare "there is
/// a loop" says nothing about where.
fn report_unsettled(module: &Module, unstable: impl Iterator<Item = SignalId>) -> ! {
    let unstable: Vec<&str> = unstable
        .map(|id| module.signals[id].name.as_str())
        .collect();
    panic!(
        "combinational logic did not settle after {MAX_SETTLE_PASSES} passes -- these signals \
         are still changing, so one of them depends on itself with no register in between: \
         {unstable:?}"
    );
}

fn mask(value: u64, width: u32) -> u64 {
    if width >= 64 {
        value
    } else {
        value & ((1u64 << width) - 1)
    }
}

#[cfg(test)]
mod tests;
