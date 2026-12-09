//! Verilog frontend: parses source via `sv-parser` and lowers the result
//! into `ictus_ir`.
//!
//! v1 scope, matching `ictus_ir`'s current shape (see that crate's doc
//! comment): ANSI-style modules (`module foo (input wire clk, ...)`) --
//! the first in the file is the top, and any other can be instantiated by
//! name and is flattened into its parent (see `lower_instances` and
//! `flatten_instance`, decisions.md D30) -- where ports may inherit
//! direction from the previous one in the list (`input clk, resetn,` --
//! see `lower_port`), any number of clocked
//! `always @(posedge clk) begin ... end` blocks, combinational
//! `always @*`/`always @(*)`/`always_comb` blocks (see
//! `lower_comb_process`; an *explicit* sensitivity list, `negedge`,
//! `always_ff` and `always_latch` are all rejected rather than skipped --
//! silently skipping anything that wasn't `posedge` is what hid the
//! missing combinational support for as long as it did), `if`/`else`/`else if`
//! chains (lowered to nested `Stmt::If` -- see `lower_if` -- no new IR
//! needed), `case`/`casez`/`casex` (wildcard bits only on a case *item*'s
//! own literal -- see `lower_case`/`lower_case_value`), both non-blocking
//! (`<=`) and blocking (`=`) assignment -- which differ only in *when*
//! the write lands, and so share one `lower_procedural_assign` and differ
//! only in which `Stmt` it emits; see decisions.md D23 --
//! internal `wire`/`reg` declarations naming one or more
//! signals per declaration (`reg a, b, c;` -- see `lower_internal_signal`)
//! in addition to ports, array/memory signals (`reg [7:0] mem [0:3];` --
//! one unpacked `[high:low]` dimension, internal signals only, read and
//! written one element at a time at a runtime index; see
//! `lower_array_index` and `ictus_ir::Signal::depth`), `#(parameter
//! [7:0] X = 1)` *and* `localparam`
//! (sharing one resolution pass and name table -- see `lower_parameters`;
//! neither is a signal, and neither ever appears in `ictus_ir::Module` at
//! all, since every reference is resolved to a plain `Expr::Literal`
//! directly at lowering time), a default/value expression built from
//! Verilog's separate *constant*-expression grammar (`lower_constant_expr`/
//! `lower_constant_primary` -- literals, an earlier parameter/localparam
//! reference, `+ - *`, the ternary operator, and concatenation; see
//! `try_const_fold`, reused everywhere else in this file a compile-time
//! constant is needed, for why this and the general expression grammar
//! ultimately build the same `ictus_ir::Expr` shape), constant and
//! variable bit-select, constant part-select, concatenation
//! (plain `{a,b}` and replication/multiple concatenation `{N{a,b}}` --
//! see `lower_multiple_concatenation`, which needs no new IR: the count
//! must fold to a compile-time constant, same restriction a bit-select/
//! part-select bound already has, and the result is just the inner
//! concatenation's own parts physically repeated `N` times), and the
//! ternary operator on the *read* side (`x[3]`, `x[i]`, `x[7:0]`, `{a,b}`,
//! `{4{a,b}}`, `c ? a : b`; no indexed part-select `x[base +: width]`), plus
//! on the *assignment-target* side: a *constant* bit-select/part-select as
//! a procedural-assignment target (`x[7:0] <= v;`, picorv32's
//! `mem_rdata_q[...] <= ...` style -- see `lower_select_target_range`),
//! and a concatenation of such targets (`{a, b[3:0]} <= v;`, picorv32's
//! `{mem_rdata_q[31:25], mem_rdata_q[11:7]} <= ...` style -- see
//! `lower_concat_target_assign`, which splits it into one plain
//! assignment statement per part rather than needing new IR; a
//! *nested* concatenation inside the target is rejected, not guessed at).
//! A variable index/indexed-range target, and any select or concatenation
//! as a *continuous*-assignment target, are still rejected: a procedural
//! assignment reaches a shared write path that does the read-modify-write
//! (`ictus_kernel`'s `apply_write`), and a continuous one has no
//! equivalent -- see the
//! `NetLvalue::Lvalue` check in `lower_continuous_assign`. And expressions
//! built from literals (decimal/binary/hex, not octal; a 4-state `x`/`z`
//! digit -- whole-value or mixed with real digits, any base, *outside* a
//! `case`/`casez`/`casex` item's own wildcard matching -- resolves to the
//! bit `0`, see `parse_binary_literal_value`/`parse_hex_literal_value`
//! and decisions.md D19), signal references, unary logical `!`, bitwise
//! complement `~`, and the reduction operators `& | ^ ~& ~| ~^`/`^~` (see
//! `lower_expr`'s `E::Unary` arm and `ictus_ir::Expr::BitwiseNot`/
//! `ReduceAnd`/`ReduceOr`/`ReduceXor`'s doc comments -- NAND/NOR/XNOR
//! compose `BitwiseNot` with a reduction at lowering time rather than
//! getting their own IR), the binary operators
//! `+ - * << >> >>> & | ^ == != < <= > >= && ||` -- several of which key
//! off whether their operands are `$signed(...)`: `>>>` lowers to a real
//! arithmetic shift only for a `$signed(...)` left operand (the only case
//! Verilog makes it differ from `>>`), `>>` of a `$signed(...)` value is
//! rejected rather than shifting that value's sign-extension bits down,
//! and an ordering comparison lowers to a real *signed* comparison when
//! *both* operands are `$signed(...)` (rejecting the mixed case, which
//! Verilog compares unsigned via a truncation this doesn't implement) --
//! see `apply_binary_op`. And the `$signed(...)`
//! system function (see `lower_system_function_call` and
//! `ictus_ir::Expr::Signed`'s doc comment -- it sign-extends a value into
//! a wider assignment target, and marks operands for the signed-aware
//! operators listed above; it is *not* a general signed type system, so
//! anything beyond those is rejected rather than guessed at). Also lowers a
//! statement-level call to a *provably-empty* task (`some_task;`, no
//! arguments -- see `lower_task_call_statement` and
//! `lower_task_declarations`) as a true no-op, since v1 doesn't model
//! task execution at all; picorv32 relies on exactly this for its own
//! `` `assert(...) `` macro, which expands to a call to a deliberately-empty
//! task when assertions are compiled out. A call to any other task (a
//! real body, arguments, a system task, a task not declared in this
//! module) is rejected, not silently treated as a no-op. `lower_expr`'s
//! `E::Binary` arm also corrects a real `sv-parser` precedence-handling
//! gap: it
//! mis-associates an *unparenthesized* ternary immediately following a
//! binary operator's right operand (`a > c ? a : c` structured as if it
//! were `a > (c ? a : c)`, when real Verilog precedence makes `(a > c) ?
//! a : c` the only correct reading) -- confirmed empirically, not
//! assumed, against both forms; see that arm's own comment and
//! decisions.md D13 for the full story. Anything else in the source is
//! either ignored (other module items) or produces an error, deliberately
//! -- silently mis-lowering an unsupported construct would make this
//! project's own differential testing (docs/architecture.md, Validation
//! strategy) meaningless. Also lowers single-assignment continuous
//! `assign target = expr;` statements (net-targeted only -- see
//! `lower_continuous_assign`) into `ictus_ir::Assign`, *and* the
//! equivalent net-declaration form `wire x = expr;` (see
//! `lower_net_decl_assigns`), which IEEE 1800 defines as the same thing
//! and which real designs use far more; both are collected in one pass so
//! they keep their source order relative to each other. A *variable*
//! initializer (`reg x = 0;`) looks identical, means something else
//! entirely, and is rejected -- see `reject_variable_initializer`.
//!
//! `generate if` is elaborated before any of that: its condition is folded
//! against the resolved parameters and only the selected branch is
//! lowered (see `elaborate_generates`), module instantiation is rejected
//! rather than skipped, and a signal driven from more than one place is
//! refused (see `reject_multiple_drivers`) -- decisions.md D27, and the
//! reason both exist: until then every branch was lowered, and picorv32
//! was right only by coincidence.
//!
//! Every index into a signal is translated through the range the signal
//! was declared with -- `reg [8:1] r`, `reg [0:7] q`, `mem [1:4]` -- into
//! the 0-based bit position (or array slot) the kernel uses; see
//! `DeclaredRange` and decisions.md D34. A declaration marked `signed` is
//! rejected until literal signedness is tracked
//! (`reject_signed_declaration`).
//!
//! Every expression is sized and typed by the `width` module before it
//! reaches the IR -- IEEE 1800's context-determined widths (§11.6) and
//! expression signedness (§11.8.1) -- so that the kernel's plain 64-bit
//! evaluation gives Verilog's value; see that module's comment and
//! decisions.md D31. It is applied where each assignment, condition and
//! `case` is built, not afterwards: `{cout, sum} <= a + b` is split into
//! slices, and has to be sized against the whole target first to keep its
//! carry.
//!
//! Widen this as later phases need more of the language. The whole of
//! phase 0's picorv32 benchmark design lowers through here cleanly and
//! *executes* correctly -- its base, compressed, multiply and divide
//! instructions in six configurations, matching Icarus on every traced
//! port, every cycle, and on the register file. Getting there turned up
//! defects that each let the design lower, run, and produce plausible
//! output while being wrong; see decisions.md D25 through D33. `for` loops
//! are unrolled here, while lowering (see `lower_for`), so no loop reaches
//! the IR. Remaining gaps, in rough order of value: `reg signed`
//! declarations (the keyword is currently ignored), declared ranges that
//! don't end at bit 0, and compound assignment (`+=`).

mod wide;
mod width;

use ictus_ir::{
    Assign, CaseArm, CaseValue, ClockedProcess, CombProcess, Direction, Expr, InitialProcess, Module,
    Signal, SignalId, Stmt,
};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use sv_parser::{
    parse_sv, unwrap_node, AlwaysConstruct, AnsiPortDeclaration, ConditionalStatement,
    ContinuousAssignNet, DataDeclaration, DecimalNumber, EdgeIdentifier, IntegralNumber, Locate,
    NonblockingAssignment, Number, PortDirection, RefNode, SeqBlock, StatementItem,
    StatementOrNull, SyntaxTree,
};

/// Bundles the module being lowered with its resolved parameter table and
/// its set of provably-empty task names, threaded through statement/
/// expression lowering so `lower_primary`/`lower_task_call_statement` can
/// resolve an identifier against them. Derefs to `Module` so every
/// existing `module.signal_id(...)`/`module.signals[...]` call site
/// throughout this file keeps working unchanged -- only those two
/// functions need the extra fields directly. Neither parameters nor
/// tasks ever appear in the final `ictus_ir::Module`: a parameter
/// reference is fully resolved to an `Expr::Literal` during lowering (see
/// `lower_parameters`), and a call to an empty task lowers to no
/// statements at all (see `lower_task_declarations`), so the IR and the
/// kernel never need to know either existed.
///
/// The same goes for `integer` variables: v1 supports them only as `for`
/// loop variables, and a loop is unrolled at lowering time, so inside each
/// copy of the body the variable is a constant -- bound in `parameters`,
/// exactly like a parameter -- and outside a loop it can't be used at all
/// (see `lower_for`). `integers` holds their names, so that a use outside
/// a loop gets an error saying so rather than "unknown signal".
#[derive(Clone, Copy)]
struct Ctx<'a> {
    module: &'a Module,
    parameters: &'a HashMap<String, (u64, u32)>,
    empty_tasks: &'a HashSet<String>,
    integers: &'a HashSet<String>,
    /// Each signal's declared ranges; see `DeclaredRange`.
    ranges: &'a HashMap<SignalId, SignalRanges>,
}

impl Ctx<'_> {
    /// The declared range a select into `base` is indexed against: a
    /// signal's own declaration, or `[width-1:0]` for anything else -- a
    /// parameter or loop variable, which are plain by construction.
    fn packed_range(&self, base: &Expr) -> Result<DeclaredRange, String> {
        match base {
            Expr::Ref(id) => Ok(self
                .ranges
                .get(id)
                .map(|r| r.packed)
                .unwrap_or_else(|| DeclaredRange::plain(self.module.signals[*id].width))),
            other => Ok(DeclaredRange::plain(expr_width(other, self.module)?)),
        }
    }
}

impl<'a> std::ops::Deref for Ctx<'a> {
    type Target = Module;
    fn deref(&self) -> &Module {
        self.module
    }
}

/// Lowers the first ANSI-style module in `path`, with every parameter at
/// its declared default. See `lower_file_with_parameters` to override
/// some.
pub fn lower_file(path: &Path) -> Result<Module, String> {
    lower_file_with_parameters(path, &[])
}

/// Lowers the first ANSI-style module in `path`, overriding some of its
/// top-level parameters -- what Icarus's `-P` and Verilator's `-G` do.
///
/// An override replaces the parameter's default *before* anything later
/// in the module is resolved, so everything derived from it follows: a
/// later parameter or `localparam` whose default reads it, a packed range
/// sized by it, and -- the reason this exists -- which branch of every
/// `generate if` is selected. picorv32's `BARREL_SHIFTER`, `TWO_CYCLE_ALU`
/// and friends are exactly this kind of parameter, and without overrides
/// only one side of each of their branches could ever be run.
///
/// Rejected rather than guessed at, each with an error naming it:
///
/// * a name that isn't a parameter of this module -- a typo would
///   otherwise run the default configuration and look like success;
/// * a `localparam`, which Verilog does not allow to be overridden;
/// * a value that doesn't fit the parameter's declared width. Icarus
///   silently truncates here (`-P...BARREL_SHIFTER=2` on a `[0:0]`
///   parameter gives 0), which is exactly the kind of surprise a
///   configuration flag shouldn't have;
/// * the same name given twice.
pub fn lower_file_with_parameters(
    path: &Path,
    overrides: &[(&str, u64)],
) -> Result<Module, String> {
    let mut override_map: HashMap<String, u64> = HashMap::new();
    for &(name, value) in overrides {
        if override_map.insert(name.to_string(), value).is_some() {
            return Err(format!("parameter '{name}' is overridden more than once"));
        }
    }

    let defines = std::collections::HashMap::new();
    let includes: Vec<std::path::PathBuf> = vec![];
    let (tree, _) = parse_sv(path, &defines, &includes, false, false)
        .map_err(|e| format!("parse error: {e}"))?;

    // Every ANSI-style module in the file, by name. The first one is the
    // design's top, as it has always been; the rest are there to be
    // instantiated.
    let mut library: Library = HashMap::new();
    let mut top = None;
    for node in tree.into_iter() {
        if let RefNode::ModuleDeclarationAnsi(declaration) = node {
            let name = module_name(declaration, &tree)?;
            top.get_or_insert(declaration);
            if library.insert(name.clone(), declaration).is_some() {
                return Err(format!("module '{name}' is declared more than once"));
            }
        }
    }
    let top = top.ok_or("no ANSI-style module declaration found")?;

    let mut module = lower_module(top, &tree, &override_map, &library, &mut Vec::new())?;
    reject_multiple_clocks(&module)?;
    // Last, on the whole flattened design: a signal wider than 64 bits
    // becomes 64-bit chunks here, and nothing wider survives (wide.rs).
    wide::split_wide_signals(&mut module)?;
    Ok(module)
}

/// Every ANSI-style module declared in the file being lowered, by name --
/// what an instantiation can refer to.
type Library<'a> = HashMap<String, &'a sv_parser::ModuleDeclarationAnsi>;

fn module_name(
    declaration: &sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
) -> Result<String, String> {
    let name_node =
        unwrap_node!(declaration, ModuleIdentifier).ok_or("module has no identifier")?;
    let name_simple =
        unwrap_node!(name_node, SimpleIdentifier).ok_or("module identifier unreadable")?;
    Ok(ident_str(name_simple, tree)
        .ok_or("could not read module identifier")?
        .to_string())
}

/// Lowers one module, with its parameters overridden by `override_map`,
/// into a flat `ictus_ir::Module` -- flat including every module it
/// instantiates, which are lowered by calling this recursively and then
/// merged in by `flatten_instance`. See docs/decisions.md D30.
///
/// `stack` holds the names of the modules currently being lowered, outer
/// to inner, so a module that (directly or indirectly) instantiates itself
/// is reported instead of recursing forever.
fn lower_module<'a>(
    module_node: &'a sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
    override_map: &HashMap<String, u64>,
    library: &Library<'a>,
    stack: &mut Vec<String>,
) -> Result<Module, String> {
    let mut module = Module {
        name: module_name(module_node, tree)?,
        ..Default::default()
    };

    // Resolved before anything else, matching source order (`module foo
    // #(parameters) (ports)`) and so that a parameter's default value can
    // reference an *earlier* parameter, per real Verilog elaboration
    // order -- see lower_parameters. Overrides are applied as each
    // parameter is reached, so later defaults see the overridden value.
    let parameters = lower_parameters(module_node, tree, override_map)?;

    // Decides which branch of every `generate if` exists, now that the
    // parameters its conditions read are known. Every walk below consults
    // it and skips anything inside a branch that wasn't selected -- see
    // `elaborate_generates` for why that has to be a filter on every walk
    // rather than something done once.
    let elab = elaborate_generates(module_node, tree, &parameters)?;

    // Scanned up front, same reasoning as parameters: a task-call
    // statement (see lower_task_call_statement) needs to know whether the
    // task it names has a provably-empty body before it can decide
    // whether to accept the call as a no-op.
    let empty_tasks = lower_task_declarations(module_node, tree, &elab)?;

    // A port that omits its own `input`/`output` keyword (`input clk,
    // resetn,` -- resetn has no keyword of its own) inherits the
    // direction of the previous port in the same list, per IEEE 1800 --
    // real, common style (picorv32 uses it in its very first two ports),
    // not an edge case. last_direction tracks that across the loop.
    let mut last_direction: Option<Direction> = None;
    // Each signal's ranges as declared, so an index into it can be turned
    // into a bit position -- see `DeclaredRange`.
    let mut ranges: HashMap<SignalId, SignalRanges> = HashMap::new();
    for port_node in module_node.into_iter() {
        if let RefNode::AnsiPortDeclaration(port) = port_node {
            let (signal, packed) = lower_port(port, tree, &mut last_direction, &parameters)?;
            let id = module.push_signal(signal);
            ranges.insert(
                id,
                SignalRanges {
                    packed,
                    unpacked: None,
                },
            );
        }
    }

    // `integer` variables don't become signals: see `Ctx`.
    let mut integers = HashSet::new();
    for decl_node in module_node.into_iter() {
        match decl_node {
            RefNode::NetDeclaration(sv_parser::NetDeclaration::NetType(net))
                if !elab.excludes(&**net) =>
            {
                for (signal, signal_ranges) in lower_internal_signal(&**net, tree, &parameters)? {
                    let id = module.push_signal(signal);
                    ranges.insert(id, signal_ranges);
                }
            }
            RefNode::DataDeclaration(DataDeclaration::Variable(var)) if !elab.excludes(&**var) => {
                reject_variable_initializer(var, tree)?;
                let signals = lower_internal_signal(&**var, tree, &parameters)?;
                if is_integer_declaration(var)? {
                    for (signal, _) in signals {
                        if signal.depth.is_some() {
                            return Err(format!(
                                "an array of integers ('{}') is not supported in v1",
                                signal.name
                            ));
                        }
                        integers.insert(signal.name);
                    }
                } else {
                    for (signal, signal_ranges) in signals {
                        let id = module.push_signal(signal);
                        ranges.insert(id, signal_ranges);
                    }
                }
            }
            _ => {}
        }
    }

    // Every remaining item (always blocks, assigns) may reference a
    // signal *or* a parameter, so all of them lower through `ctx` rather
    // than `&module` directly from here on. `ctx` borrows `module`
    // immutably for the rest of this scope, so its results are collected
    // into plain Vecs here and only written into `module` once that
    // borrow ends, rather than pushing into `module` while `ctx` is still
    // alive (which the borrow checker won't allow).
    let ctx = Ctx {
        module: &module,
        parameters: &parameters,
        empty_tasks: &empty_tasks,
        integers: &integers,
        ranges: &ranges,
    };

    let mut clocked_processes = Vec::new();
    let mut comb_processes = Vec::new();
    for always_node in module_node.into_iter() {
        if let RefNode::AlwaysConstruct(always) = always_node {
            if elab.excludes(always) {
                continue;
            }
            match lower_always(always, tree, &ctx)? {
                LoweredAlways::Clocked(process) => clocked_processes.push(process),
                LoweredAlways::Combinational(process) => comb_processes.push(process),
            }
        }
    }

    // `initial` blocks, in source order. They used to be skipped without a
    // word, so a register given a power-on value this way (wbuart32's
    // `initial r_setup = INITIAL_SETUP;`) silently started at 0. The body
    // lowers like any other process's, so a statement form v1 can't run --
    // a delay, `$display`, an event wait -- is an error here, not dropped.
    let mut initial_processes = Vec::new();
    for node in module_node.into_iter() {
        if let RefNode::InitialConstruct(initial) = node {
            if elab.excludes(initial) {
                continue;
            }
            let body = lower_statement_or_null(&initial.nodes.1, tree, &ctx)
                .map_err(|e| format!("initial block: {e}"))?;
            initial_processes.push(InitialProcess { body });
        }
    }

    // Continuous assignments come in two spellings -- a standalone
    // `assign mem_xfer = ...;` and a net declaration carrying an
    // initializer, `wire mem_done = ...;`, which IEEE 1800 defines as
    // exactly equivalent to `wire mem_done; assign mem_done = ...;`.
    //
    // Both are collected in one pass, so `assigns` keeps their source
    // order however the two are interleaved. The kernel settles to a
    // fixpoint, so this order no longer affects any result -- it only
    // keeps the lowered module readable against the source, and saves a
    // settling pass in the common case where the source is already
    // written in dependency order.
    //
    // This runs after the signal walk rather than inside it, because a
    // right-hand side may reference any signal in the module, including
    // ones declared further down.
    let mut assigns = Vec::new();
    for node in module_node.into_iter() {
        match node {
            RefNode::ContinuousAssign(sv_parser::ContinuousAssign::Net(net))
                if !elab.excludes(&**net) =>
            {
                assigns.push(lower_continuous_assign(net, tree, &ctx)?);
            }
            RefNode::NetDeclaration(sv_parser::NetDeclaration::NetType(net))
                if !elab.excludes(&**net) =>
            {
                assigns.extend(lower_net_decl_assigns(net, tree, &ctx)?);
            }
            _ => {}
        }
    }

    // Instances are lowered while `ctx` is still available, because what a
    // port is connected to is an expression in *this* module's scope. Each
    // child is lowered completely -- its own instances included -- and
    // merged in once `ctx`'s borrow of `module` has ended.
    let instances = lower_instances(module_node, tree, &ctx, &elab, library, stack)?;

    module.clocked_processes = clocked_processes;
    module.comb_processes = comb_processes;
    module.assigns = assigns;
    module.initial_processes = initial_processes;
    for instance in instances {
        flatten_instance(&mut module, instance)?;
    }

    // After flattening, so a conflict across an instance boundary -- a
    // child's output driving a signal the parent also drives -- is caught
    // like any other.
    reject_multiple_drivers(&module)?;

    Ok(module)
}

/// An instance whose module has been lowered and whose port connections
/// have been resolved in the parent's scope, waiting to be merged into
/// the parent by `flatten_instance`.
struct PendingInstance {
    name: String,
    child: Module,
    /// What each of the child's ports (keyed by its id in `child`) is
    /// connected to, as an expression already lowered in the *parent's*
    /// scope. An entry of `None` is an explicitly empty connection,
    /// `.port()`; a port with no entry at all wasn't mentioned. The two
    /// mean the same thing -- the port is unconnected.
    connections: HashMap<SignalId, Option<Expr>>,
}

/// Finds every module instantiation in the parts of `module_node` that
/// elaboration kept, lowers the instantiated module (recursively, with the
/// parameter values the instantiation gives it), and resolves each port
/// connection in this module's scope.
///
/// Supported: `child #(.P(value), ...) name (.port(expr), ...);`, the
/// named form picorv32 and most real RTL use, with any number of
/// instances per statement. Rejected, each loudly: positional parameters
/// and positional ports (they depend on declaration order, which is a
/// real source of bugs and not needed yet); `.*` and the implicit `.port`
/// shorthand; instance arrays (`child u[3:0] (...)`); an unknown module
/// or port; a duplicate instance name or port connection; and a module
/// that instantiates itself.
fn lower_instances<'a>(
    module_node: &'a sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
    ctx: &Ctx,
    elab: &Elaboration,
    library: &Library<'a>,
    stack: &mut Vec<String>,
) -> Result<Vec<PendingInstance>, String> {
    let ident_of = |node: RefNode| -> Result<String, String> {
        let simple = unwrap_node!(node, SimpleIdentifier).ok_or("identifier unreadable")?;
        Ok(ident_str(simple, tree)
            .ok_or("identifier unreadable")?
            .to_string())
    };

    let mut pending = Vec::new();
    let mut instance_names = HashSet::new();

    for node in module_node.into_iter() {
        let RefNode::ModuleInstantiation(instantiation) = node else {
            continue;
        };
        if elab.excludes(instantiation) {
            continue;
        }

        let child_name = ident_of(RefNode::from(&instantiation.nodes.0))?;
        let child_node = *library.get(&child_name).ok_or_else(|| {
            format!(
                "instantiation of '{child_name}': no ANSI-style module by that name is \
                 declared in this file"
            )
        })?;
        if stack.contains(&child_name) {
            return Err(format!(
                "module '{child_name}' instantiates itself (through {}), which would never \
                 finish elaborating",
                stack.join(" -> ")
            ));
        }

        // Parameter values are expressions in *this* module's scope --
        // they may name this module's own parameters -- and must fold to
        // constants, since they select generate branches and widths in the
        // child exactly as a top-level override does.
        let mut child_overrides: HashMap<String, u64> = HashMap::new();
        if let Some(assignment) = &instantiation.nodes.1 {
            match &assignment.nodes.1.nodes.1 {
                None => {}
                Some(sv_parser::ListOfParameterAssignments::Ordered(_)) => {
                    return Err(format!(
                        "instantiation of '{child_name}' passes parameters by position, which \
                         v1 doesn't support -- name them: `#(.NAME(value))`"
                    ));
                }
                Some(sv_parser::ListOfParameterAssignments::Named(named)) => {
                    for parameter in named.nodes.0.contents() {
                        let name = ident_of(RefNode::from(&parameter.nodes.1))?;
                        // `.NAME()` -- present but empty -- keeps the default.
                        let Some(value_node) = &parameter.nodes.2.nodes.1 else {
                            continue;
                        };
                        let sv_parser::ParamExpression::MintypmaxExpression(mintypmax) = value_node
                        else {
                            return Err(format!(
                                "parameter '{name}' of '{child_name}' is given a type or `$`, \
                                 which v1 doesn't support"
                            ));
                        };
                        let sv_parser::MintypmaxExpression::Expression(expr) = &**mintypmax else {
                            return Err(format!(
                                "parameter '{name}' of '{child_name}' is given a min:typ:max \
                                 value, which v1 doesn't support"
                            ));
                        };
                        let lowered = lower_expr(expr, tree, ctx)?;
                        let value = try_const_fold(&lowered).ok_or_else(|| {
                            format!(
                                "parameter '{name}' of '{child_name}' must be a compile-time \
                                 constant, but is {lowered:?}"
                            )
                        })?;
                        if child_overrides.insert(name.clone(), value).is_some() {
                            return Err(format!(
                                "parameter '{name}' of '{child_name}' is given more than once"
                            ));
                        }
                    }
                }
            }
        }

        for instance in instantiation.nodes.2.contents() {
            let instance_name = ident_of(RefNode::from(&instance.nodes.0.nodes.0))?;
            if !instance.nodes.0.nodes.1.is_empty() {
                return Err(format!(
                    "instance array '{instance_name}' of '{child_name}' is not supported in v1"
                ));
            }
            if !instance_names.insert(instance_name.clone()) {
                return Err(format!(
                    "two instances in module '{}' are both named '{instance_name}'",
                    ctx.name
                ));
            }

            stack.push(ctx.name.clone());
            let child = lower_module(child_node, tree, &child_overrides, library, stack)
                .map_err(|e| format!("in instance '{instance_name}' of '{child_name}': {e}"))?;
            stack.pop();

            let mut connections = HashMap::new();
            match &instance.nodes.1.nodes.1 {
                None => {}
                Some(sv_parser::ListOfPortConnections::Ordered(_)) => {
                    return Err(format!(
                        "instance '{instance_name}' of '{child_name}' connects ports by \
                         position, which v1 doesn't support -- name them: `.port(signal)`"
                    ));
                }
                Some(sv_parser::ListOfPortConnections::Named(named)) => {
                    for connection in named.nodes.0.contents() {
                        let sv_parser::NamedPortConnection::Identifier(connection) = connection
                        else {
                            return Err(format!(
                                "instance '{instance_name}' uses `.*`, which v1 doesn't support"
                            ));
                        };
                        let port = ident_of(RefNode::from(&connection.nodes.2))?;
                        let port_id = child
                            .signal_id(&port)
                            .filter(|&id| child.signals[id].direction.is_some())
                            .ok_or_else(|| format!("'{child_name}' has no port named '{port}'"))?;
                        let Some(paren) = &connection.nodes.3 else {
                            return Err(format!(
                                "instance '{instance_name}' connects `.{port}` implicitly, \
                                 which v1 doesn't support -- write `.{port}({port})`"
                            ));
                        };
                        // A connection behaves as an assignment to the
                        // port, so it is sized like one (see `width`). A
                        // plain signal -- what an output must be -- comes
                        // back unchanged, so aliasing still sees it.
                        let port_width = child.signals[port_id].width;
                        let expr = match &paren.nodes.1 {
                            Some(expr) => Some(width::for_assignment(
                                lower_expr(expr, tree, ctx)?,
                                port_width,
                                ctx,
                            )?),
                            None => None,
                        };
                        if connections.insert(port_id, expr).is_some() {
                            return Err(format!(
                                "instance '{instance_name}' connects port '{port}' twice"
                            ));
                        }
                    }
                }
            }

            pending.push(PendingInstance {
                name: instance_name,
                child,
                connections,
            });
        }
    }

    Ok(pending)
}

/// Merges a lowered instance into its parent -- the flattening step
/// docs/decisions.md D30 chooses over keeping a hierarchy in the kernel.
///
/// Every signal of the child becomes a signal of the parent named
/// `<instance>.<name>` (nested instances nest the prefix), with one
/// exception that matters: a port connected straight to a whole parent
/// signal of the same width is *not* copied -- the child's references to
/// the port are pointed at the parent's signal instead. A clock is the
/// case that shows why. Connecting `.clk(clk)` by copying would give the
/// child's `always @(posedge clk)` a clock that is a *different signal*
/// from the parent's, fed by a continuous assignment; aliasing makes it
/// the same signal, so "the whole design has one clock" stays a fact the
/// lowered module can be checked for (`reject_multiple_clocks`).
///
/// Anything else is connected by a continuous assignment, which is how
/// IEEE 1800 describes a port connection anyway, and which gives Verilog's
/// width coercion for free (the kernel masks every write to its target's
/// width):
///
/// * an input connected to an expression, or to a signal of a different
///   width: a copy of the port, driven by `port = expression`;
/// * an output connected to a parent signal of a different width: a copy
///   of the port, with `signal = port` in the parent.
///
/// Rejected: an output connected to anything but a whole signal (a
/// part-select or concatenation would need a continuous assignment to
/// part of a signal, which v1 doesn't support), and an *input* left
/// unconnected -- Verilog lets it float to `z`, which this 2-state kernel
/// can't represent, and it is far more often a mistake than a choice. An
/// output left unconnected is simply a signal nothing reads.
fn flatten_instance(parent: &mut Module, instance: PendingInstance) -> Result<(), String> {
    let PendingInstance {
        name: instance_name,
        child,
        mut connections,
    } = instance;

    let same_shape = |a: &Signal, b: &Signal| a.width == b.width && a.depth == b.depth;
    let mut remap: Vec<SignalId> = Vec::with_capacity(child.signals.len());
    let mut port_assigns = Vec::new();

    for (child_id, signal) in child.signals.iter().enumerate() {
        let copy = |parent: &mut Module| {
            parent.push_signal(Signal {
                name: format!("{instance_name}.{}", signal.name),
                width: signal.width,
                direction: None,
                depth: signal.depth,
            })
        };

        let id = match signal.direction {
            None => copy(parent),
            Some(Direction::Input) => match connections.remove(&child_id).flatten() {
                Some(Expr::Ref(target)) if same_shape(&parent.signals[target], signal) => target,
                Some(expr) => {
                    let id = copy(parent);
                    port_assigns.push(Assign {
                        target: id,
                        value: expr,
                    });
                    id
                }
                None => {
                    return Err(format!(
                        "input port '{}' of instance '{instance_name}' is not connected -- \
                         Verilog would leave it floating at z, which this 2-state kernel \
                         can't represent",
                        signal.name
                    ));
                }
            },
            Some(Direction::Output) => match connections.remove(&child_id).flatten() {
                Some(Expr::Ref(target)) if same_shape(&parent.signals[target], signal) => target,
                Some(Expr::Ref(target)) => {
                    let id = copy(parent);
                    port_assigns.push(Assign {
                        target,
                        value: Expr::Ref(id),
                    });
                    id
                }
                Some(other) => {
                    return Err(format!(
                        "output port '{}' of instance '{instance_name}' is connected to \
                         something other than a whole signal ({other:?}), which v1 doesn't \
                         support",
                        signal.name
                    ));
                }
                None => copy(parent),
            },
        };
        remap.push(id);
    }

    let map = |id: SignalId| remap[id];
    for mut process in child.clocked_processes {
        process.clock = map(process.clock);
        for stmt in &mut process.body {
            stmt.remap_signals(&map);
        }
        parent.clocked_processes.push(process);
    }
    for mut process in child.comb_processes {
        for stmt in &mut process.body {
            stmt.remap_signals(&map);
        }
        parent.comb_processes.push(process);
    }
    for mut process in child.initial_processes {
        for stmt in &mut process.body {
            stmt.remap_signals(&map);
        }
        parent.initial_processes.push(process);
    }
    for mut assign in child.assigns {
        assign.target = map(assign.target);
        assign.value.remap_signals(&map);
        parent.assigns.push(assign);
    }
    // Already in the parent's numbering: their expressions were lowered in
    // the parent's scope, and their child-side ends were given parent ids
    // above.
    parent.assigns.extend(port_assigns);

    Ok(())
}

/// Rejects a design whose clocked processes are not all clocked by the
/// same signal.
///
/// The kernel's `tick()` is one rising edge of *every* clocked process at
/// once, so it has always assumed a single clock -- and before instances
/// that was nearly always true by construction. With them, a child's
/// clock is whatever its `clk` port is connected to, which could be a
/// divided or gated version of the parent's, and ticking it together with
/// everything else would be silently wrong. Aliasing a port connected
/// straight to the parent's clock (see `flatten_instance`) is what keeps
/// an ordinary hierarchy on one clock *signal*, so this check can be exact.
fn reject_multiple_clocks(module: &Module) -> Result<(), String> {
    let mut clocks: Vec<SignalId> = module.clocked_processes.iter().map(|p| p.clock).collect();
    clocks.sort_unstable();
    clocks.dedup();
    if clocks.len() > 1 {
        let names: Vec<&str> = clocks
            .iter()
            .map(|&id| module.signals[id].name.as_str())
            .collect();
        return Err(format!(
            "the design's clocked processes use more than one clock ({names:?}); v1 simulates \
             a single clock domain, and ticking these together would be silently wrong"
        ));
    }
    Ok(())
}

/// Rejects a signal driven from more than one place -- more than one
/// clocked process, combinational process or continuous assignment in
/// total. Several statements inside the *same* process writing it are
/// fine; that is ordinary sequential code.
///
/// This is a structural invariant that catches frontend bugs as well as
/// design bugs, and it exists because of one. Before `generate if` was
/// elaborated, picorv32 lowered with its ALU signals driven by both a
/// clocked and a combinational process, and simulated correctly only
/// because the combinational one happened to run last. No test caught it
/// until one sampled between clock edges; this check would have refused
/// the design outright. picorv32 as correctly elaborated has no signal
/// with more than one driver.
///
/// As a statement about Verilog it is deliberately stricter than the
/// language. Two continuous assignments to one net are legal and resolved
/// by the net type (a conflict reads `x`), which a 2-state kernel cannot
/// represent. Two `always` blocks writing one variable are legal but race,
/// and synthesis refuses them. The case this does turn away that is both
/// legal *and* well-defined is two blocks writing disjoint bit ranges or
/// different elements of one signal -- a real, if uncommon, style that
/// would need per-bit driver tracking to accept safely.
fn reject_multiple_drivers(module: &Module) -> Result<(), String> {
    fn collect_targets(stmts: &[Stmt], out: &mut HashSet<SignalId>) {
        for stmt in stmts {
            match stmt {
                Stmt::NonBlockingAssign { target, .. } | Stmt::BlockingAssign { target, .. } => {
                    out.insert(*target);
                }
                Stmt::ArrayAssign { array, .. } | Stmt::BlockingArrayAssign { array, .. } => {
                    out.insert(*array);
                }
                Stmt::If {
                    then_branch,
                    else_branch,
                    ..
                } => {
                    collect_targets(then_branch, out);
                    collect_targets(else_branch, out);
                }
                Stmt::Case { arms, default, .. } => {
                    for arm in arms {
                        collect_targets(&arm.body, out);
                    }
                    collect_targets(default, out);
                }
            }
        }
    }

    let mut drivers: HashMap<SignalId, Vec<String>> = HashMap::new();
    let mut note = |id: SignalId, driver: String| drivers.entry(id).or_default().push(driver);

    for (i, process) in module.clocked_processes.iter().enumerate() {
        let mut targets = HashSet::new();
        collect_targets(&process.body, &mut targets);
        for id in targets {
            note(id, format!("clocked always block #{}", i + 1));
        }
    }
    for (i, process) in module.comb_processes.iter().enumerate() {
        let mut targets = HashSet::new();
        collect_targets(&process.body, &mut targets);
        for id in targets {
            note(id, format!("combinational always block #{}", i + 1));
        }
    }
    for assign in &module.assigns {
        note(assign.target, "a continuous assignment".to_string());
    }

    // Reported in signal order, so the error is the same on every run.
    let mut driven: Vec<_> = drivers.into_iter().collect();
    driven.sort_by_key(|(id, _)| *id);

    // A module's own input is driven from outside it, by definition, so
    // anything inside driving one is a second driver the lists above can't
    // see. Flattening makes this reachable -- a child's output connected to
    // the parent's input port is aliased onto it -- and it would otherwise
    // be silently overwritten by whatever drives the input.
    if let Some((id, sources)) = driven
        .iter()
        .find(|(id, _)| module.signals[*id].direction == Some(Direction::Input))
    {
        return Err(format!(
            "input port '{}' is driven from inside the module ({}), which can't be right: an \
             input is driven by whatever the module is connected to",
            module.signals[*id].name,
            sources.join(", ")
        ));
    }

    if let Some((id, sources)) = driven.iter().find(|(_, sources)| sources.len() > 1) {
        return Err(format!(
            "signal '{}' is driven from more than one place ({}), which v1 does not support: \
             two continuous drivers need a resolution rule a 2-state kernel doesn't have, and \
             two processes writing one signal race",
            module.signals[*id].name,
            sources.join(", ")
        ));
    }
    Ok(())
}

/// The result of elaborating a module's `generate` constructs: the source
/// spans of every branch that was **not** selected.
///
/// It is a filter rather than a transformed tree because every walk in
/// this file iterates the module with sv-parser's deep iterator, which
/// descends into a `generate if` and yields the contents of *both*
/// branches. That is exactly the bug this exists to fix: before it,
/// picorv32's `generate if (TWO_CYCLE_ALU)` produced both the clocked
/// ALU and the combinational one, driving the same signals, and the
/// design worked only because the combinational one happened to run
/// last. Each walk asks `excludes` about the items it cares about and
/// skips the ones inside an unselected branch.
///
/// Spans are byte offsets into the *preprocessed* source, the same
/// coordinate system every `Locate` in the tree uses.
struct Elaboration {
    excluded: Vec<(usize, usize)>,
}

impl Elaboration {
    /// Whether `node` lies inside a branch elaboration did not select.
    /// Decided by the node's first source position, which is enough: a
    /// node either lies wholly inside a branch or wholly outside it.
    fn excludes<'a, T>(&self, node: &'a T) -> bool
    where
        &'a T: IntoIterator<Item = RefNode<'a>>,
    {
        first_offset(node).is_some_and(|offset| self.contains(offset))
    }

    fn contains(&self, offset: usize) -> bool {
        self.excluded
            .iter()
            .any(|&(start, end)| (start..end).contains(&offset))
    }
}

/// The first source position anywhere in `node`, or `None` for a node
/// with no text at all.
fn first_offset<'a, T>(node: &'a T) -> Option<usize>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    node.into_iter().find_map(|n| match n {
        RefNode::Locate(l) => Some(l.offset),
        _ => None,
    })
}

/// The source span `[start, end)` covering all of `node`'s text.
fn span_of<'a, T>(node: &'a T) -> Option<(usize, usize)>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    let (mut start, mut end) = (usize::MAX, 0);
    for n in node {
        if let RefNode::Locate(l) = n {
            start = start.min(l.offset);
            end = end.max(l.offset + l.len);
        }
    }
    (start < end).then_some((start, end))
}

/// Elaborates the module's `generate` constructs against its resolved
/// parameters: each `generate if` condition is folded to a compile-time
/// constant and the branch it doesn't select is recorded as excluded.
/// `else if` chains need no special handling -- the nested `if` sits
/// inside the outer one's `else` branch, so it is either excluded along
/// with it or evaluated in its own right.
///
/// The walk is in source order, outer constructs before inner ones, so a
/// construct inside an already-excluded branch is skipped rather than
/// evaluated. That matters beyond efficiency: an unselected branch may
/// contain things this frontend would reject, and rejecting code that
/// doesn't exist in the elaborated design would be as wrong as lowering
/// it.
///
/// A module instantiation inside a *selected* branch is lowered like any
/// other (see `lower_instances`); one in an unselected branch doesn't
/// exist, which is what lets picorv32 name `picorv32_pcpi_fast_mul` in a
/// branch its configuration doesn't take. (Before instantiation was
/// supported, one in a selected branch was rejected here -- and before
/// *that*, silently dropped, the D25 failure: picorv32 with `ENABLE_MUL=1`
/// would have lowered with no multiplier and no error.)
///
/// Rejected, when they lie in code that *does* exist:
///
/// * **`generate for` and `generate case`.** Both are legitimate and
///   neither is needed yet; a `for` would also need genvar scoping.
/// * **A parameter declared inside any `generate if`**, selected or not.
///   `lower_parameters` has already run by this point, over the whole
///   module, so a `localparam` inside a branch is already in the table --
///   and the common idiom of declaring the same name in both branches
///   would silently resolve to whichever came last.
fn elaborate_generates(
    module_node: &sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<Elaboration, String> {
    let mut elab = Elaboration {
        excluded: Vec::new(),
    };
    let mut generate_ifs: Vec<(usize, usize)> = Vec::new();

    for node in module_node.into_iter() {
        match node {
            RefNode::IfGenerateConstruct(generate) => {
                if elab.excludes(generate) {
                    continue;
                }
                generate_ifs.extend(span_of(generate));

                let cond_node = &generate.nodes.1.nodes.1;
                let cond = lower_constant_expr(cond_node, tree, parameters)?;
                let selected = try_const_fold(&cond).ok_or_else(|| {
                    format!(
                        "a `generate if` condition must be a compile-time constant, but this one \
                         could not be evaluated: {cond:?}"
                    )
                })? != 0;

                let unselected = if selected {
                    generate
                        .nodes
                        .3
                        .as_ref()
                        .and_then(|(_else, block)| span_of(block))
                } else {
                    span_of(&generate.nodes.2)
                };
                elab.excluded.extend(unselected);
            }
            RefNode::LoopGenerateConstruct(generate) if !elab.excludes(generate) => {
                return Err("`generate for` is not supported in v1".to_string());
            }
            RefNode::CaseGenerateConstruct(generate) if !elab.excludes(generate) => {
                return Err("`generate case` is not supported in v1".to_string());
            }
            _ => {}
        }
    }

    // Checked after the walk, once every `generate if` span is known.
    let in_generate_if =
        |offset: usize| generate_ifs.iter().any(|&(s, e)| (s..e).contains(&offset));
    for node in module_node.into_iter() {
        let offset = match node {
            RefNode::ParameterDeclaration(p) => first_offset(p),
            RefNode::LocalParameterDeclaration(p) => first_offset(p),
            _ => continue,
        };
        if offset.is_some_and(in_generate_if) {
            return Err(
                "a parameter or localparam declared inside a `generate if` is not supported in \
                 v1 -- parameters are resolved before generate branches are selected, so one \
                 declared in both branches would silently take whichever value came last"
                    .to_string(),
            );
        }
    }

    Ok(elab)
}

/// Parses every `#(parameter ...)` *and* `localparam ...` declaration in
/// the module into one shared name -> (value, width) table -- v1 doesn't
/// support instantiation at all, so the one real difference between the
/// two (a `parameter` can be overridden at instantiation, a `localparam`
/// never can) doesn't matter yet; both are simply named compile-time
/// constants. Neither is ever simulated as a signal -- every reference is
/// fully resolved to an `Expr::Literal` right here at lowering time,
/// substituted directly into the expression tree (see `lower_primary`),
/// so `ictus_ir::Module` and the kernel never need to know either exists.
/// Walking the whole module in one pass, in source order, and growing the
/// same table as it goes (rather than resolving parameters and
/// localparams in two separate passes) is what makes cross-references
/// work: a `localparam` can reference an earlier `parameter` (picorv32's
/// `regindex_bits` references three of its own module parameters, e.g.
/// `localparam integer regindex_bits = (ENABLE_REGS_16_31 ? 5 : 4) +
/// ENABLE_IRQ*ENABLE_IRQ_QREGS;`) simply because, by source order, the
/// `#(parameter ...)` port list is always visited before the module
/// body's own `localparam`s are. This is a pragmatic "declaration
/// precedes use" assumption, not a real dependency solve -- correct for
/// every real case found so far, not guaranteed by the Verilog grammar
/// itself in general.
fn lower_parameters(
    module_node: &sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
    overrides: &HashMap<String, u64>,
) -> Result<HashMap<String, (u64, u32)>, String> {
    let mut parameters = HashMap::new();
    let mut applied = HashSet::new();

    for node in module_node.into_iter() {
        match node {
            RefNode::ParameterDeclarationParam(param_decl) => {
                resolve_param_assignments(
                    &param_decl.nodes.1,
                    &param_decl.nodes.2,
                    tree,
                    &mut parameters,
                    ParamKind::Overridable {
                        overrides,
                        applied: &mut applied,
                    },
                )?;
            }
            RefNode::LocalParameterDeclarationParam(local_decl) => {
                resolve_param_assignments(
                    &local_decl.nodes.1,
                    &local_decl.nodes.2,
                    tree,
                    &mut parameters,
                    ParamKind::Local { overrides },
                )?;
            }
            _ => {}
        }
    }

    // An override that matched nothing is a typo or a stale configuration,
    // and running the default instead would look exactly like success.
    let mut unknown: Vec<&str> = overrides
        .keys()
        .map(String::as_str)
        .filter(|name| !applied.contains(*name))
        .collect();
    unknown.sort_unstable();
    if !unknown.is_empty() {
        return Err(format!(
            "cannot override parameter(s) {unknown:?}: this module declares no parameter by \n             that name"
        ));
    }

    Ok(parameters)
}

/// Whether the declarations `resolve_param_assignments` is looking at can
/// be overridden -- a `parameter` can, a `localparam` never can -- along
/// with the overrides to apply and a record of which ones were used.
enum ParamKind<'o> {
    Overridable {
        overrides: &'o HashMap<String, u64>,
        applied: &'o mut HashSet<String>,
    },
    Local {
        overrides: &'o HashMap<String, u64>,
    },
}

/// Shared body for one `#(parameter ...)` or `localparam ...` declaration
/// -- `ParameterDeclarationParam` and `LocalParameterDeclarationParam`
/// have identical `(Keyword, DataTypeOrImplicit, ListOfParamAssignments)`
/// shapes (different Rust types, since sv-parser generates a distinct
/// struct per grammar production, but the same fields), so this takes
/// just the two fields that actually matter rather than being duplicated
/// per keyword.
fn resolve_param_assignments(
    data_type: &sv_parser::DataTypeOrImplicit,
    assignments: &sv_parser::ListOfParamAssignments,
    tree: &SyntaxTree,
    parameters: &mut HashMap<String, (u64, u32)>,
    mut kind: ParamKind,
) -> Result<(), String> {
    reject_signed_declaration(data_type, "a parameter")?;
    let width = match unwrap_node!(data_type, PackedDimensionRange) {
        Some(range_node) => {
            let range = lower_packed_range(range_node, tree, parameters)?;
            // A parameter becomes a plain literal wherever it's used, which
            // carries no declared range -- so a select into one (`P[1]`)
            // would read it as `[width-1:0]`. Only that shape is accepted.
            if !range.is_plain() {
                return Err(format!(
                    "a parameter declared with the range `[{}:{}]` is not supported in v1 -- \
                     only a range ending at 0, `[n:0]`",
                    range.left, range.right
                ));
            }
            range.width()
        }
        // No explicit range. A typed one (`localparam integer
        // regindex_bits = ...;`) is 32 bits, `integer`'s width. A bare
        // `parameter X = ...;` has no width of its own: IEEE 1364-2005
        // 12.2 gives it the width of its final value, so `localparam OP =
        // 7'h13;` is 7 bits. (It used to be 32 here, which put 25 extra
        // zero bits into `{..., OP}` -- SERV's compdec.) 0 stands for "not
        // known until the value is", below.
        None => match data_type {
            sv_parser::DataTypeOrImplicit::DataType(_) => 32,
            sv_parser::DataTypeOrImplicit::ImplicitDataType(_) => 0,
        },
    };

    for assignment in assignments.nodes.0.contents() {
        let ident = unwrap_node!(&assignment.nodes.0, SimpleIdentifier)
            .ok_or("parameter has no identifier")?;
        let name = ident_str(ident, tree)
            .ok_or("parameter identifier unreadable")?
            .to_string();

        let overridden = match &mut kind {
            ParamKind::Local { overrides } => {
                if overrides.contains_key(&name) {
                    return Err(format!(
                        "'{name}' is a localparam, which Verilog does not allow to be \
                         overridden -- only a `parameter` can be"
                    ));
                }
                None
            }
            ParamKind::Overridable { overrides, applied } => {
                let value = overrides.get(&name).copied();
                if value.is_some() {
                    applied.insert(name.clone());
                }
                value
            }
        };

        let (value, width) = match overridden {
            // An override is a plain number -- an unsized decimal, as far
            // as Verilog is concerned -- so an unranged parameter it lands
            // on takes that literal's 32 bits.
            Some(value) => {
                let width = if width == 0 { 32 } else { width };
                if width < 64 && value >> width != 0 {
                    return Err(format!(
                        "override {name}={value} does not fit the parameter's {width}-bit \
                         declared width"
                    ));
                }
                // The default isn't evaluated at all when overridden, as in
                // Verilog: it would be computed only to be thrown away.
                (value, width)
            }
            None => {
                let Some((_, default)) = &assignment.nodes.2 else {
                    return Err(format!(
                        "parameter '{name}' has no default value, and no override supplies \
                         one"
                    ));
                };
                let (value, value_width) =
                    lower_constant_param_expression(default, tree, parameters)
                        .map_err(|e| format!("parameter '{name}' default: {e}"))?;
                let width = if width == 0 { value_width } else { width };
                let value = if width < 64 {
                    value & ((1u64 << width) - 1)
                } else {
                    value
                };
                (value, width)
            }
        };

        parameters.insert(name, (value, width));
    }

    Ok(())
}

/// Lowers a `parameter`/`localparam` default value -- Verilog's
/// `ConstantParamExpression -> ConstantMintypmaxExpression -> ...`
/// grammar, a genuinely separate parallel hierarchy from the general
/// `Expression`/`Primary` `lower_expr`/`lower_primary` consume (also used
/// for a packed-range bound, `[msb:lsb]` -- see `lower_packed_range`,
/// which shares this same walk). Builds an ordinary `ictus_ir::Expr` via
/// `lower_constant_expr` (reusing `apply_binary_op`, exactly like the
/// general grammar does) and then folds it down to a plain `u64` with
/// `try_const_fold` -- guaranteed to succeed, since `lower_constant_expr`
/// can only ever produce a tree built from literals and already-resolved
/// parameter references (never a signal), but going through the same
/// fold helper used elsewhere keeps there being exactly one definition of
/// "is this actually constant" in the whole crate.
fn lower_constant_param_expression(
    expr: &sv_parser::ConstantParamExpression,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<(u64, u32), String> {
    let sv_parser::ConstantParamExpression::ConstantMintypmaxExpression(mtm) = expr else {
        return Err("parameter/localparam default must be a constant expression in v1".to_string());
    };
    let expr = match &**mtm {
        sv_parser::ConstantMintypmaxExpression::Unary(ce) => {
            lower_constant_expr(ce, tree, parameters)?
        }
        sv_parser::ConstantMintypmaxExpression::Ternary(_) => {
            return Err(
                "min:typ:max parameter/localparam values are not supported in v1".to_string(),
            )
        }
    };
    let value = try_const_fold(&expr)
        .ok_or_else(|| "does not reduce to a compile-time constant".to_string())?;
    Ok((value, constant_expr_width(&expr)?))
}

/// Lowers Verilog's *constant*-expression grammar (`ConstantExpression`)
/// -- required for parameter/localparam defaults and packed-range bounds,
/// where only compile-time constants are legal -- into the same
/// `ictus_ir::Expr` shape the general grammar (`lower_expr`) produces,
/// reusing `apply_binary_op` so there's one definition of what each
/// operator means, not two. Only the forms real designs have needed so
/// far are handled: a literal, a reference to an *earlier* parameter/
/// localparam (see `lower_constant_primary`), `+ - *`, and the ternary
/// operator. Anything else (system functions, `inside`, ...) is rejected,
/// not guessed at.
fn lower_constant_expr(
    expr: &sv_parser::ConstantExpression,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<Expr, String> {
    use sv_parser::ConstantExpression as CE;
    match expr {
        CE::ConstantPrimary(primary) => lower_constant_primary(primary, tree, parameters),
        CE::Binary(binary) => {
            let op_text = symbol_text(&binary.nodes.1, tree).ok_or("binary operator unreadable")?;
            let lhs = lower_constant_expr(&binary.nodes.0, tree, parameters)?;
            let rhs = lower_constant_expr(&binary.nodes.3, tree, parameters)?;
            apply_binary_op(op_text, lhs, rhs)
        }
        CE::Ternary(ternary) => {
            let cond = lower_constant_expr(&ternary.nodes.0, tree, parameters)?;
            let then_val = lower_constant_expr(&ternary.nodes.3, tree, parameters)?;
            let else_val = lower_constant_expr(&ternary.nodes.5, tree, parameters)?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_val: Box::new(then_val),
                else_val: Box::new(else_val),
            })
        }
        other => Err(format!(
            "constant expression form not supported in v1: {other:?}"
        )),
    }
}

/// The `ConstantPrimary` half of `lower_constant_expr` -- a literal, or a
/// reference to an already-resolved parameter/localparam (looked up in
/// the `parameters` table being built up by `lower_parameters`, so only
/// an *earlier* declaration is visible -- see that function's doc
/// comment). A select on the parameter reference itself (`FOO[3:0]`,
/// legal Verilog syntax on a parameter but not used by any real case
/// found so far) is rejected, not silently ignored.
fn lookup_constant_parameter(
    name: &str,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<Expr, String> {
    let &(value, width) = parameters.get(name).ok_or_else(|| {
        format!("reference to unknown parameter '{name}' in a constant expression")
    })?;
    Ok(Expr::Literal { value, width })
}

fn lower_constant_primary(
    primary: &sv_parser::ConstantPrimary,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<Expr, String> {
    use sv_parser::ConstantPrimary as CP;
    match primary {
        CP::PrimaryLiteral(lit) => match &**lit {
            sv_parser::PrimaryLiteral::Number(number) => lower_number(number, tree),
            other => Err(format!(
                "literal form not supported in a constant expression in v1: {other:?}"
            )),
        },
        CP::PsParameter(p) => {
            let select = &p.nodes.1;
            let has_select = select.nodes.0.is_some()
                || !select.nodes.1.nodes.0.is_empty()
                || select.nodes.2.is_some();
            if has_select {
                return Err(
                    "indexing into a parameter reference is not supported in a constant \
                     expression in v1"
                        .to_string(),
                );
            }
            let ident = unwrap_node!(&p.nodes.0, SimpleIdentifier)
                .ok_or("parameter reference identifier unreadable")?;
            let name = ident_str(ident, tree).ok_or("parameter reference identifier unreadable")?;
            lookup_constant_parameter(name, parameters)
        }
        // sv-parser's constant-expression grammar can parse a *bare*
        // identifier with no parentheses at all as a "constant function
        // call" instead of `PsParameter` -- confirmed empirically:
        // picorv32's own `ENABLE_REGS_16_31` (17 characters, no arguments
        // anywhere near it) parses this way inside
        // `localparam integer irqregs_offset = ENABLE_REGS_16_31 ? 32 : 16;`.
        // v1 has no notion of a constant *function* at all (`function` is
        // never lowered -- confirmed picorv32.v doesn't define one), so a
        // zero-argument call here is really just a parameter reference the
        // parser happened to classify differently, not a real function
        // call; one *with* arguments would be a genuine constant function
        // call this frontend can't evaluate, and is rejected.
        CP::ConstantFunctionCall(call) => {
            let sv_parser::SubroutineCall::TfCall(tf_call) = &call.nodes.0.nodes.0 else {
                return Err(
                    "this constant function/subroutine call form is not supported in v1"
                        .to_string(),
                );
            };
            if tf_call.nodes.2.is_some() {
                return Err(
                    "a constant function call with arguments is not supported in v1 (no \
                     `function` is lowered at all in v1, so this can only be a parameter \
                     reference sv-parser classified as a function call)"
                        .to_string(),
                );
            }
            let ident = unwrap_node!(&tf_call.nodes.0, SimpleIdentifier)
                .ok_or("parameter reference identifier unreadable")?;
            let name = ident_str(ident, tree).ok_or("parameter reference identifier unreadable")?;
            lookup_constant_parameter(name, parameters)
        }
        CP::MintypmaxExpression(paren) => match &paren.nodes.0.nodes.1 {
            sv_parser::ConstantMintypmaxExpression::Unary(ce) => {
                lower_constant_expr(ce, tree, parameters)
            }
            sv_parser::ConstantMintypmaxExpression::Ternary(_) => {
                Err("min:typ:max expressions are not supported in v1".to_string())
            }
        },
        CP::Concatenation(concat) => {
            if concat.nodes.1.is_some() {
                return Err(
                    "indexing into a concatenation is not supported in a constant expression \
                     in v1"
                        .to_string(),
                );
            }
            let exprs = concat.nodes.0.nodes.0.nodes.1.contents();
            if exprs.is_empty() {
                return Err("an empty concatenation `{}` is not supported in v1".to_string());
            }
            let mut parts = Vec::with_capacity(exprs.len());
            for e in exprs {
                let lowered = lower_constant_expr(e, tree, parameters)?;
                let width = constant_expr_width(&lowered)?;
                parts.push((lowered, width));
            }
            Ok(Expr::Concat(parts))
        }
        other => Err(format!(
            "constant primary form not supported in v1: {other:?}"
        )),
    }
}

/// Attempts to fold an already-lowered `Expr` down to a plain constant --
/// used both by `lower_constant_param_expression` (where the result is
/// guaranteed constant by construction, since the constant-expression
/// grammar has no way to reference a signal at all) and, more
/// significantly, by the handful of places that lower a value through the
/// *general* expression grammar (`lower_expr`) but still require a
/// compile-time constant -- most notably a bit-select target's index
/// (`x[regindex_bits-1] <= v;`, picorv32's own real case: `regindex_bits`
/// resolves to `Expr::Literal` via `lower_primary`'s parameter fallback,
/// so the whole `Expr::Sub(Literal, Literal)` tree this folds is
/// constant, even though it was built by the same general-purpose path
/// that would just as happily build `Expr::Sub(Ref(signal), Literal)` for
/// a genuinely non-constant index). `Expr::Ref` and `Expr::DynamicBitSelect`
/// are the only two forms that return `None` -- a real signal value, or an
/// index that depends on one, simply isn't known until simulation runs.
/// Every other `Expr` variant is handled, deliberately exhaustively (no
/// wildcard arm): this mirrors `ictus_kernel::interpreter::eval_expr`'s own logic
/// (duplicated rather than shared across the crate boundary -- constant
/// folding is a frontend/elaboration-time concern, evaluation is the
/// kernel's runtime concern; different phases, so some overlap is
/// expected, not a sign the crates should be coupled), so if a new `Expr`
/// variant is ever added, this fails to compile until someone decides
/// whether it can be constant-folded, rather than silently defaulting to
/// "not foldable."
fn try_const_fold(expr: &Expr) -> Option<u64> {
    let mask = |value: u64, width: u32| {
        if width >= 64 {
            value
        } else {
            value & ((1u64 << width) - 1)
        }
    };
    let bool_val = |b: bool| u64::from(b);

    match expr {
        Expr::Literal { value, .. } => Some(*value),
        // An array element's value comes from simulation state, so it's
        // never a compile-time constant -- not even with a constant index.
        Expr::Ref(_) | Expr::DynamicBitSelect { .. } | Expr::ArrayRead { .. } => None,
        Expr::Not(inner) => Some(bool_val(try_const_fold(inner)? == 0)),
        Expr::BitwiseNot(inner, width) => Some(mask(!try_const_fold(inner)?, *width)),
        Expr::ReduceAnd(inner, width) => {
            let value = mask(try_const_fold(inner)?, *width);
            Some(bool_val(value == mask(u64::MAX, *width)))
        }
        Expr::ReduceOr(inner, width) => Some(bool_val(mask(try_const_fold(inner)?, *width) != 0)),
        Expr::ReduceXor(inner, width) => {
            let value = mask(try_const_fold(inner)?, *width);
            Some(bool_val(value.count_ones() % 2 == 1))
        }
        Expr::Add(lhs, rhs) => Some(try_const_fold(lhs)?.wrapping_add(try_const_fold(rhs)?)),
        Expr::Sub(lhs, rhs) => Some(try_const_fold(lhs)?.wrapping_sub(try_const_fold(rhs)?)),
        Expr::Mul(lhs, rhs) => Some(try_const_fold(lhs)?.wrapping_mul(try_const_fold(rhs)?)),
        // Same out-of-range-shift rules as `ictus_kernel::interpreter::eval_expr`'s own
        // arms for these (64-or-more shifts everything out for a logical
        // shift; an arithmetic one clamps to 63, which already replicates
        // the sign bit everywhere).
        Expr::Shl(lhs, rhs) => {
            let value = try_const_fold(lhs)?;
            let shift = u32::try_from(try_const_fold(rhs)?).ok()?;
            Some(value.checked_shl(shift).unwrap_or(0))
        }
        Expr::Shr(lhs, rhs) => {
            let value = try_const_fold(lhs)?;
            let shift = u32::try_from(try_const_fold(rhs)?).ok()?;
            Some(value.checked_shr(shift).unwrap_or(0))
        }
        Expr::AShr(lhs, rhs) => {
            let value = try_const_fold(lhs)? as i64;
            let shift = u32::try_from(try_const_fold(rhs)?)
                .unwrap_or(u32::MAX)
                .min(63);
            Some((value >> shift) as u64)
        }
        Expr::And(lhs, rhs) => Some(try_const_fold(lhs)? & try_const_fold(rhs)?),
        Expr::Or(lhs, rhs) => Some(try_const_fold(lhs)? | try_const_fold(rhs)?),
        Expr::Xor(lhs, rhs) => Some(try_const_fold(lhs)? ^ try_const_fold(rhs)?),
        Expr::Eq(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? == try_const_fold(rhs)?)),
        Expr::Ne(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? != try_const_fold(rhs)?)),
        Expr::Lt(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? < try_const_fold(rhs)?)),
        Expr::Le(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? <= try_const_fold(rhs)?)),
        Expr::Gt(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? > try_const_fold(rhs)?)),
        Expr::Ge(lhs, rhs) => Some(bool_val(try_const_fold(lhs)? >= try_const_fold(rhs)?)),
        Expr::SignedLt(lhs, rhs) => Some(bool_val(
            (try_const_fold(lhs)? as i64) < (try_const_fold(rhs)? as i64),
        )),
        Expr::LogicalAnd(lhs, rhs) => Some(bool_val(
            try_const_fold(lhs)? != 0 && try_const_fold(rhs)? != 0,
        )),
        Expr::LogicalOr(lhs, rhs) => Some(bool_val(
            try_const_fold(lhs)? != 0 || try_const_fold(rhs)? != 0,
        )),
        Expr::Select { base, msb, lsb } => Some(mask(try_const_fold(base)? >> lsb, msb - lsb + 1)),
        Expr::Concat(parts) => {
            let mut result = 0u64;
            for (part, width) in parts {
                result = (result << width) | mask(try_const_fold(part)?, *width);
            }
            Some(result)
        }
        Expr::Ternary {
            cond,
            then_val,
            else_val,
        } => {
            if try_const_fold(cond)? != 0 {
                try_const_fold(then_val)
            } else {
                try_const_fold(else_val)
            }
        }
        Expr::Signed(inner, width) => {
            let width = *width;
            let value = try_const_fold(inner)?;
            if width == 0 || width >= 64 {
                Some(value)
            } else {
                let value = mask(value, width);
                if (value >> (width - 1)) & 1 == 1 {
                    Some(value | (u64::MAX << width))
                } else {
                    Some(value)
                }
            }
        }
    }
}

/// Like `expr_width`, but for an `Expr` built entirely by
/// `lower_constant_expr`/`lower_constant_primary` -- which never produce
/// `Expr::Ref` (a constant expression can only reference an
/// already-resolved parameter, which always becomes `Expr::Literal`), so
/// no `Module` is ever needed here to look up a signal's width the way
/// `expr_width` needs one for the general case.
fn constant_expr_width(expr: &Expr) -> Result<u32, String> {
    match expr {
        Expr::Literal { width, .. } => Ok(*width),
        Expr::Concat(parts) => Ok(parts.iter().map(|(_, w)| w).sum()),
        Expr::Ternary {
            then_val, else_val, ..
        } => Ok(constant_expr_width(then_val)?.max(constant_expr_width(else_val)?)),
        // Same self-determined-width rule as `expr_width`'s equivalent
        // arm, kept in step with it deliberately: a `localparam` whose
        // value concatenates `A + B` should not fail where the identical
        // expression in a general context succeeds.
        Expr::And(lhs, rhs)
        | Expr::Or(lhs, rhs)
        | Expr::Xor(lhs, rhs)
        | Expr::Add(lhs, rhs)
        | Expr::Sub(lhs, rhs)
        | Expr::Mul(lhs, rhs) => Ok(constant_expr_width(lhs)?.max(constant_expr_width(rhs)?)),
        Expr::BitwiseNot(_, width) | Expr::Signed(_, width) => Ok(*width),
        Expr::Shl(lhs, _) | Expr::Shr(lhs, _) | Expr::AShr(lhs, _) => constant_expr_width(lhs),
        Expr::Select { msb, lsb, .. } => Ok(msb - lsb + 1),
        Expr::Not(_)
        | Expr::ReduceAnd(..)
        | Expr::ReduceOr(..)
        | Expr::ReduceXor(..)
        | Expr::Eq(..)
        | Expr::Ne(..)
        | Expr::Lt(..)
        | Expr::Le(..)
        | Expr::Gt(..)
        | Expr::Ge(..)
        | Expr::SignedLt(..)
        | Expr::LogicalAnd(..)
        | Expr::LogicalOr(..) => Ok(1),
        other => Err(format!(
            "concatenation operand's width can't be determined in a constant expression in v1: \
             {other:?}"
        )),
    }
}

/// Scans every `task ... endtask` declaration in the module and returns
/// the names of the ones with a *provably empty* body -- every one of its
/// top-level statements is a no-op per `statement_is_noop` (recursing
/// into `begin...end` blocks, since picorv32's own `empty_statement` task
/// is written as `begin end`, not literally zero top-level statements;
/// local variable/port declarations inside the task don't affect this
/// check either way, since declaring a local does nothing observable on
/// its own). This is the only thing v1 ever learns about a task: it
/// doesn't model task execution, ports, or local state at all, so a call
/// is only ever accepted (as a no-op -- see `lower_task_call_statement`)
/// when the task's body is provably empty; a task with any real statement
/// in it, at any nesting depth, is left out of the returned set entirely;
/// downstream, a call to a name that isn't in the set is rejected the
/// same way whether that's because the task has a real body or because
/// no such task exists.
fn lower_task_declarations(
    module_node: &sv_parser::ModuleDeclarationAnsi,
    tree: &SyntaxTree,
    elab: &Elaboration,
) -> Result<HashSet<String>, String> {
    let mut empty_tasks = HashSet::new();

    for node in module_node.into_iter() {
        let RefNode::TaskDeclaration(task) = node else {
            continue;
        };
        if elab.excludes(task) {
            continue;
        }

        let (name_node, is_empty) = match &task.nodes.2 {
            sv_parser::TaskBodyDeclaration::WithoutPort(body) => {
                (&body.nodes.1, body.nodes.4.iter().all(statement_is_noop))
            }
            sv_parser::TaskBodyDeclaration::WithPort(body) => {
                (&body.nodes.1, body.nodes.5.iter().all(statement_is_noop))
            }
        };
        let ident =
            unwrap_node!(name_node, SimpleIdentifier).ok_or("task identifier unreadable")?;
        let name = ident_str(ident, tree).ok_or("task identifier unreadable")?;

        if is_empty {
            empty_tasks.insert(name.to_string());
        }
    }

    Ok(empty_tasks)
}

/// A statement counts as a no-op for `lower_task_declarations`'s
/// emptiness check if it's a null statement (`;`, with no attributes --
/// attributes can carry tool directives, so one is conservatively treated
/// as *not* provably a no-op) or a `begin...end` block whose own
/// statements are *all*, recursively, no-ops -- picorv32's own
/// `empty_statement` task body is exactly `begin end`, an empty block,
/// not literally zero statements at the task's top level, so checking
/// only `Vec<StatementOrNull>::is_empty()` at that one level would miss
/// it. Any other statement kind (even a single one, nested arbitrarily
/// deep inside otherwise-empty blocks) makes the whole task not provably
/// empty.
fn statement_is_noop(stmt: &StatementOrNull) -> bool {
    match stmt {
        StatementOrNull::Attribute(attr) => attr.nodes.0.is_empty(),
        StatementOrNull::Statement(s) => match &s.nodes.2 {
            StatementItem::SeqBlock(seq) => seq.nodes.3.iter().all(statement_is_noop),
            _ => false,
        },
    }
}

fn ident_str<'a>(node: RefNode<'a>, tree: &'a SyntaxTree) -> Option<&'a str> {
    let locate: &Locate = match node {
        RefNode::SimpleIdentifier(x) => &x.nodes.0,
        RefNode::EscapedIdentifier(x) => &x.nodes.0,
        _ => return None,
    };
    tree.get_str(locate)
}

fn lower_port(
    port: &AnsiPortDeclaration,
    tree: &SyntaxTree,
    last_direction: &mut Option<Direction>,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<(Signal, DeclaredRange), String> {
    let ident_node =
        unwrap_node!(port, PortIdentifier).ok_or("port declaration has no identifier")?;
    let ident_simple =
        unwrap_node!(ident_node, SimpleIdentifier).ok_or("port identifier unreadable")?;
    let name = ident_str(ident_simple, tree)
        .ok_or("could not read port identifier")?
        .to_string();

    let direction = match unwrap_node!(port, PortDirection) {
        Some(RefNode::PortDirection(PortDirection::Input(_))) => Direction::Input,
        Some(RefNode::PortDirection(PortDirection::Output(_))) => Direction::Output,
        Some(_) => {
            return Err(format!(
                "port '{name}' has an unsupported direction (only input/output in v1)"
            ))
        }
        // No direction keyword of its own -- inherit from the previous
        // port in the list (see the comment at this function's call site).
        None => last_direction.ok_or_else(|| {
            format!(
                "port '{name}' has no direction, and there's no previous port to inherit one from"
            )
        })?,
    };
    *last_direction = Some(direction);

    reject_signed_declaration(port, &format!("port '{name}'"))?;
    let range = match unwrap_node!(port, PackedDimensionRange) {
        Some(range_node) => lower_packed_range(range_node, tree, parameters)?,
        None => DeclaredRange::plain(1),
    };

    // An array *port* would need the array to be addressable from outside
    // the module, which nothing in v1 (no instantiation) can do yet.
    if unwrap_node!(port, UnpackedDimension).is_some() {
        return Err(format!(
            "port '{name}' is an array (an unpacked dimension), which v1 doesn't support -- \
             only an internal `reg`/`wire` can be an array"
        ));
    }

    Ok((
        Signal {
            name,
            width: range.width(),
            direction: Some(direction),
            depth: None,
        },
        range,
    ))
}

/// Lowers a `wire`/`reg` declaration in the module body (as opposed to a
/// port declaration -- see `lower_port`) into one internal `Signal`
/// (`direction: None`) per declared name -- a single declaration can name
/// several (`reg a, b, c;`, real and common: picorv32 itself declares
/// three registers this way in one line). Generic over the declaration's
/// concrete node type (`NetDeclarationNetType` for `wire`,
/// `DataDeclarationVariable` for `reg`) since both are searched the same
/// way: collect every `NetIdentifier`/`VariableIdentifier` node in the
/// declaration's subtree -- these are the grammar's own "this is a
/// declared name" markers, used only in a declaration's own
/// name-and-optional-initializer list, never inside a general expression
/// -- so this can't accidentally pick up an unrelated identifier from an
/// initializer expression the way a blind search for any
/// `SimpleIdentifier` anywhere in the subtree could (e.g. `reg x = Y;`
/// would wrongly also match `Y`). All declared names in one declaration
/// share the same width.
fn lower_internal_signal<'a, T>(
    decl: &'a T,
    tree: &'a SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<Vec<(Signal, SignalRanges)>, String>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    reject_signed_declaration(decl, "a signal")?;
    let packed = match unwrap_node!(decl, PackedDimensionRange) {
        Some(range_node) => lower_packed_range(range_node, tree, parameters)?,
        None => DeclaredRange::plain(1),
    };

    // An *unpacked* dimension (`reg [31:0] mem [0:31];`) makes this an
    // array -- a distinct grammar node from the packed one above, so the
    // width search can't confuse the two. Its range is kept like a packed
    // one: `mem [1:4]` has elements 1 through 4, so `mem[1]` is the first
    // (see `lower_array_index`).
    let unpacked = match unwrap_node!(decl, UnpackedDimensionRange) {
        Some(RefNode::UnpackedDimensionRange(range)) => {
            let bounds = &range.nodes.0.nodes.1;
            let left = lower_constant_index(&bounds.nodes.0, tree, parameters)?;
            let right = lower_constant_index(&bounds.nodes.2, tree, parameters)?;
            Some(DeclaredRange { left, right })
        }
        // `mem [4]` (a size rather than a range) and the other unpacked
        // forms aren't lowered; only `[high:low]` is.
        Some(_) | None => match unwrap_node!(decl, UnpackedDimension) {
            Some(_) => {
                return Err(
                    "only a `[high:low]` unpacked dimension is supported in v1 (not `[size]`, \
                     an associative array, or a queue)"
                        .to_string(),
                )
            }
            None => None,
        },
    };

    let mut names = Vec::new();
    for node in decl {
        let is_declared_name = matches!(
            node,
            RefNode::NetIdentifier(_) | RefNode::VariableIdentifier(_)
        );
        if !is_declared_name {
            continue;
        }
        let simple =
            unwrap_node!(node, SimpleIdentifier).ok_or("declaration identifier unreadable")?;
        let name = ident_str(simple, tree)
            .ok_or("declaration identifier unreadable")?
            .to_string();
        names.push(name);
    }

    if names.is_empty() {
        return Err("declaration has no identifier".to_string());
    }

    // The unpacked dimension is found by searching the whole declaration,
    // which can't tell *which* name it belongs to -- fine for the one-name
    // case (every real array declaration found so far), but
    // `reg [7:0] a, mem [0:3];` would wrongly make `a` an array too.
    // Rejected rather than mis-lowered.
    if unpacked.is_some() && names.len() > 1 {
        return Err(format!(
            "an array declaration that also declares other names in the same statement \
             (`{}`) is not supported in v1 -- declare the array on its own",
            names.join(", ")
        ));
    }

    Ok(names
        .into_iter()
        .map(|name| {
            let signal = Signal {
                name,
                width: packed.width(),
                direction: None,
                depth: unpacked.map(DeclaredRange::width),
            };
            (signal, SignalRanges { packed, unpacked })
        })
        .collect())
}

/// A packed-dimension bound (`[msb:lsb]`, e.g. a port/`reg`/`wire`
/// declaration's width, or a `parameter`/`localparam`'s own declared
/// width) is Verilog's constant-expression grammar -- both bounds go
/// through the same `lower_constant_expr` walk (and `parameters` table)
/// a `parameter`/`localparam` default value does, so a bound may
/// reference a parameter (picorv32's `reg [regindex_bits-1:0] decoded_rd,
/// decoded_rs1;`, `regindex_bits` itself a `localparam`) and not just a
/// plain literal.
/// A range exactly as declared, `[left:right]` -- kept so an index written
/// against it can be turned into a bit position.
///
/// Verilog numbers a vector's bits however its declaration says. In
/// `reg [7:0] a` index 0 is the least significant bit, which is also its
/// position; but in `reg [8:1] r` the least significant bit is `r[1]`, and
/// in `reg [0:7] q` it is `q[7]` -- an *ascending* range, where the
/// left-hand index is the most significant bit. The kernel only knows
/// positions, counted from 0 at the least significant end, so every index
/// is translated here. Before this the frontend kept only a range's width,
/// and `r[1]` read the wrong bit without complaint (decisions.md D34).
///
/// Bounds are unsigned: a negative bound is rejected where the range is
/// read, since nothing needs one and a `u64` that wrapped would otherwise
/// look like a large, valid index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DeclaredRange {
    left: u32,
    right: u32,
}

impl DeclaredRange {
    /// `[width - 1 : 0]` -- what a width alone implies, and what a value
    /// with no declaration of its own (an expression, a literal) has.
    fn plain(width: u32) -> Self {
        DeclaredRange {
            left: width.saturating_sub(1),
            right: 0,
        }
    }

    fn width(self) -> u32 {
        self.left.abs_diff(self.right) + 1
    }

    /// Indices already are positions, so nothing needs translating.
    fn is_plain(self) -> bool {
        self.right == 0
    }

    /// The left-hand index is the *least* significant -- `[0:7]`.
    fn ascending(self) -> bool {
        self.left < self.right
    }

    fn low(self) -> u32 {
        self.left.min(self.right)
    }

    /// The position of index `index` (0 = least significant bit), or
    /// `None` if the declaration doesn't have that index.
    fn position(self, index: u32) -> Option<u32> {
        if index < self.low() || index > self.left.max(self.right) {
            return None;
        }
        Some(if self.ascending() {
            self.right - index
        } else {
            index - self.right
        })
    }

    /// Translates indices `first` and `second` -- as written, `x[first:
    /// second]`, or the same index twice for a single bit -- into the
    /// `(msb, lsb)` positions they select. `written_as_range` asks for
    /// Verilog's rule that a part-select runs the same way as its
    /// declaration (`r[4:1]` on `[8:1]`, `q[0:3]` on `[0:7]`); an indexed
    /// part-select has no direction of its own and skips it.
    fn positions(
        self,
        first: u32,
        second: u32,
        written_as_range: bool,
        what: &str,
    ) -> Result<(u32, u32), String> {
        if written_as_range && first != second && (first < second) != self.ascending() {
            return Err(format!(
                "{what}: the part-select `[{first}:{second}]` runs the opposite way to its \
                 declared range `[{}:{}]`, which Verilog doesn't allow",
                self.left, self.right
            ));
        }
        let position = |index| {
            self.position(index).ok_or_else(|| {
                format!(
                    "{what}: index {index} is outside its declared range `[{}:{}]` -- \
                     Verilog reads an out-of-range bit as `x`, and v1 rejects a constant \
                     select that reaches one",
                    self.left, self.right
                )
            })
        };
        let (a, b) = (position(first)?, position(second)?);
        Ok((a.max(b), a.min(b)))
    }

    /// The position a *runtime* index selects, as an expression: the index
    /// itself for a plain range, or its offset from the least significant
    /// index. An index outside the range comes out negative, which wraps to
    /// a huge position that the kernel reads as 0 -- Verilog's `x`, in two
    /// states -- exactly as an out-of-range index into a plain range does.
    fn position_expr(self, index: Expr) -> Expr {
        let lsb_index = Box::new(Expr::Literal {
            value: u64::from(self.right),
            width: 32,
        });
        if self.is_plain() {
            index
        } else if self.ascending() {
            Expr::Sub(lsb_index, Box::new(index))
        } else {
            Expr::Sub(Box::new(index), lsb_index)
        }
    }
}

/// A declared signal's ranges: the packed one (its bits), and for an array
/// the unpacked one (its elements).
#[derive(Debug, Clone, Copy)]
struct SignalRanges {
    packed: DeclaredRange,
    unpacked: Option<DeclaredRange>,
}

fn lower_packed_range(
    range_node: RefNode,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<DeclaredRange, String> {
    let RefNode::PackedDimensionRange(range) = range_node else {
        return Err(
            "packed dimension form not supported in v1 (only a plain `[msb:lsb]` range)"
                .to_string(),
        );
    };
    let constant_range = &range.nodes.0.nodes.1;
    let left = lower_constant_index(&constant_range.nodes.0, tree, parameters)?;
    let right = lower_constant_index(&constant_range.nodes.2, tree, parameters)?;
    Ok(DeclaredRange { left, right })
}

/// Rejects a declaration marked `signed` -- `reg signed [7:0] s`, `input
/// signed [7:0] a`, `parameter signed ...`.
///
/// It used to be accepted and silently ignored: the keyword was never
/// looked at, so `s` was treated as unsigned and `s >>> 1` of a negative
/// value shifted in zeros (Icarus gives 253 where Ictus gave 5). Doing it
/// properly needs something v1 doesn't have yet -- knowing which literals
/// are signed. In Verilog an unsized `1` is a signed integer, so `s + 1`
/// is signed arithmetic, and without that knowledge nearly every use of a
/// signed signal would hit the mixed-signedness rejection (decisions.md
/// D31) anyway. `$signed(...)` covers the uses picorv32 makes.
fn reject_signed_declaration<'a, T>(decl: &'a T, what: &str) -> Result<(), String>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    if decl
        .into_iter()
        .any(|node| matches!(node, RefNode::Signing(sv_parser::Signing::Signed(_))))
    {
        return Err(format!(
            "{what} is declared `signed`, which v1 doesn't support yet: it would need to know \
             which literals are signed (an unsized `1` is, in Verilog), which it doesn't. Use \
             `$signed(...)` where the value is used"
        ));
    }
    Ok(())
}

/// What an `always` block lowered to. Every block is now one of these or
/// an error -- none is silently skipped, which an earlier version did for
/// anything that wasn't `posedge` (see docs/decisions.md D25/D26: a
/// dropped block leaves its targets reading 0 forever while the design
/// still lowers and runs).
enum LoweredAlways {
    Clocked(ClockedProcess),
    Combinational(CombProcess),
}

fn lower_always(
    always: &AlwaysConstruct,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<LoweredAlways, String> {
    // `always_comb` (and the `always @*`/`always @(*)` spellings handled
    // just below) all mean the same thing: re-run whenever anything the
    // body reads changes. `always_latch` and `always_ff` are rejected --
    // `always_ff` would need its own edge handling and `always_latch`
    // deliberately-latching semantics, and guessing at either is worse
    // than saying so.
    if let sv_parser::AlwaysKeyword::AlwaysComb(_) = &always.nodes.0 {
        return Ok(LoweredAlways::Combinational(lower_comb_process(
            always, tree, module,
        )?));
    }
    if let sv_parser::AlwaysKeyword::AlwaysLatch(_) | sv_parser::AlwaysKeyword::AlwaysFf(_) =
        &always.nodes.0
    {
        return Err(
            "`always_latch` and `always_ff` are not supported in v1 (use `always @(posedge clk)` \
             or `always @*`)"
                .to_string(),
        );
    }

    let edge_node = match unwrap_node!(always, EdgeIdentifier) {
        Some(n) => n,
        None => {
            // No edge identifier: either a combinational `always @*` /
            // `always @(*)`, or an explicit sensitivity list.
            let is_star = unwrap_node!(always, EventControlAsterisk).is_some()
                || unwrap_node!(always, EventControlParenAsterisk).is_some();
            if !is_star {
                return Err(
                    "an `always` block with an explicit sensitivity list (`always @(a or b)`) is \
                     not supported in v1 -- use `always @*`, which re-runs on everything the \
                     block reads. An explicit list that is missing a signal simulates \
                     differently from the same list written as `@*`, so widening it here would \
                     silently disagree with a simulator that honours it as written"
                        .to_string(),
                );
            }
            return Ok(LoweredAlways::Combinational(lower_comb_process(
                always, tree, module,
            )?));
        }
    };
    let is_posedge = matches!(
        edge_node,
        RefNode::EdgeIdentifier(EdgeIdentifier::Posedge(_))
    );
    if !is_posedge {
        return Err(
            "a `negedge`-triggered `always` block is not supported in v1 (only \
             `always @(posedge clk)`)"
                .to_string(),
        );
    }

    let event_expr = unwrap_node!(always, EventExpressionExpression)
        .ok_or("posedge with no event expression")?;
    let clock_ident = unwrap_node!(event_expr, HierarchicalIdentifier)
        .ok_or("posedge event has no signal identifier")?;
    let clock_simple =
        unwrap_node!(clock_ident, SimpleIdentifier).ok_or("clock identifier unreadable")?;
    let clock_name = ident_str(clock_simple, tree).ok_or("clock identifier unreadable")?;
    let clock = module
        .signal_id(clock_name)
        .ok_or_else(|| format!("clock signal '{clock_name}' is not a port of this module"))?;

    let stmt_node =
        unwrap_node!(always, StatementOrNull).ok_or("always block has no statement body")?;
    let RefNode::StatementOrNull(stmt_or_null) = stmt_node else {
        unreachable!("unwrap_node! guarantees the requested variant");
    };
    let body = lower_statement_or_null(stmt_or_null, tree, module)?;

    Ok(LoweredAlways::Clocked(ClockedProcess { clock, body }))
}

/// Lowers the body of a combinational `always` block. The body uses the
/// same statement lowering as a clocked block, so nothing new is needed
/// -- these blocks are `if`/`case` plus **blocking** assignment, which is
/// exactly what makes a later statement see what an earlier one wrote.
///
/// A *non-blocking* assignment inside one is rejected. It is legal
/// Verilog and means something quite specific -- the write is deferred to
/// the NBA region, so the block's own later statements don't see it --
/// and this kernel settles combinational logic outside any clock edge,
/// with no NBA region to defer into. Accepting it as though it were
/// blocking would be the silent-wrong-answer case; see decisions.md D26.
fn lower_comb_process(
    always: &AlwaysConstruct,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<CombProcess, String> {
    let stmt_node = unwrap_node!(always, StatementOrNull)
        .ok_or("combinational always block has no statement body")?;
    let RefNode::StatementOrNull(stmt_or_null) = stmt_node else {
        unreachable!("unwrap_node! guarantees the requested variant");
    };
    let body = lower_statement_or_null(stmt_or_null, tree, module)?;
    reject_nonblocking_in_comb(&body)?;
    Ok(CombProcess { body })
}

/// Walks a combinational block's statements (into `if`/`case` arms too)
/// and rejects any non-blocking assignment. See `lower_comb_process`.
fn reject_nonblocking_in_comb(stmts: &[Stmt]) -> Result<(), String> {
    for stmt in stmts {
        match stmt {
            Stmt::NonBlockingAssign { .. } | Stmt::ArrayAssign { .. } => {
                return Err(
                    "a non-blocking assignment (`<=`) inside a combinational `always` block is \
                     not supported in v1 -- it defers the write past the block's own later \
                     statements, and combinational settling has no such deferral phase to put \
                     it in. Use `=` here"
                        .to_string(),
                );
            }
            Stmt::If {
                then_branch,
                else_branch,
                ..
            } => {
                reject_nonblocking_in_comb(then_branch)?;
                reject_nonblocking_in_comb(else_branch)?;
            }
            Stmt::Case { arms, default, .. } => {
                for arm in arms {
                    reject_nonblocking_in_comb(&arm.body)?;
                }
                reject_nonblocking_in_comb(default)?;
            }
            Stmt::BlockingAssign { .. } | Stmt::BlockingArrayAssign { .. } => {}
        }
    }
    Ok(())
}

fn lower_statement_or_null(
    node: &StatementOrNull,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    match node {
        StatementOrNull::Statement(stmt) => lower_statement_item(&stmt.nodes.2, tree, module),
        StatementOrNull::Attribute(_) => {
            Err("a null/attribute-only statement is not supported in v1".to_string())
        }
    }
}

fn lower_statement_item(
    item: &StatementItem,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    match item {
        StatementItem::SeqBlock(seq) => lower_seq_block(seq, tree, module),
        StatementItem::NonblockingAssignment(b) => {
            let (assign, _semicolon) = &**b;
            lower_nonblocking_assign(assign, tree, module)
        }
        StatementItem::ConditionalStatement(cond) => Ok(vec![lower_if(cond, tree, module)?]),
        StatementItem::CaseStatement(case) => Ok(vec![lower_case(case, tree, module)?]),
        StatementItem::BlockingAssignment(b) => {
            let (assign, _semicolon) = &**b;
            lower_blocking_assign(assign, tree, module)
        }
        StatementItem::SubroutineCallStatement(call) => {
            lower_task_call_statement(call, tree, module)
        }
        StatementItem::LoopStatement(loop_stmt) => match &**loop_stmt {
            sv_parser::LoopStatement::For(for_loop) => lower_for(for_loop, tree, module),
            _ => Err(
                "only `for` loops are supported in v1 -- no `while`, `repeat`, `forever`, \
                 `do ... while` or `foreach`"
                    .to_string(),
            ),
        },
        _ => Err(
            "statement form not supported in v1 (only begin/end blocks, if/else, case, \
             blocking and non-blocking assignment, a `for` loop, and a call to a \
             provably-empty task)"
                .to_string(),
        ),
    }
}

/// Lowers a task-call statement (`some_task;`) -- v1 doesn't model task
/// execution at all (no ports, no local state, no statement bodies run),
/// so the only call this can honestly accept is one to a task whose body
/// is *provably empty* (see `lower_task_declarations`), lowered as zero
/// statements (a true no-op) rather than guessed at. picorv32 relies on
/// exactly this: its own `` `assert(...) `` macro expands, when
/// assertions are compiled out, to a call to `empty_statement;`, a
/// deliberately-empty task used as a no-op placeholder. A call to any
/// *other* task -- one with a real body, or one not declared in this
/// module at all (a system task, a task from another scope, `disable`,
/// ...) -- is rejected rather than silently treated as a no-op, since
/// that could just as easily discard real behavior in a different
/// design; so could a call *with* arguments (even to an otherwise-empty
/// task, since v1 has no notion of task ports to bind them to), so that's
/// rejected too.
fn lower_task_call_statement(
    call: &sv_parser::SubroutineCallStatement,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    let sv_parser::SubroutineCallStatement::SubroutineCall(inner) = call else {
        return Err("this task/function call statement form is not supported in v1".to_string());
    };
    let (subroutine_call, _semicolon) = &**inner;
    let sv_parser::SubroutineCall::TfCall(tf_call) = subroutine_call else {
        return Err(
            "only a plain task call is supported in v1 (no system task, method call, or randomize())"
                .to_string(),
        );
    };

    if tf_call.nodes.2.is_some() {
        return Err(
            "a task call with arguments is not supported in v1 (only a call to a \
             provably-empty, zero-argument task)"
                .to_string(),
        );
    }

    let ident = unwrap_node!(&tf_call.nodes.0, SimpleIdentifier)
        .ok_or("task call identifier unreadable")?;
    let name = ident_str(ident, tree).ok_or("task call identifier unreadable")?;

    if module.empty_tasks.contains(name) {
        Ok(Vec::new())
    } else {
        Err(format!(
            "call to task '{name}' is not supported in v1 -- only a call to a task whose body \
             is provably empty (a no-op placeholder, e.g. picorv32's own `empty_statement`) is \
             supported"
        ))
    }
}

/// The most iterations one `for` loop may unroll to. Real loops over bits
/// and words are far below it; the point is to fail cleanly on a loop that
/// never ends rather than lower forever.
const MAX_LOOP_ITERATIONS: u32 = 1 << 16;

/// Lowers a `for` loop by *unrolling* it: the loop is run here, while
/// lowering, and the body is emitted once per iteration with the loop
/// variable replaced by that iteration's value. No loop reaches the IR or
/// the kernel. This is what a synthesis tool does with the same loop, and
/// it's only possible because the loop's control -- its start value,
/// condition and step -- must be compile-time constants: built from
/// literals, parameters and the loop variable itself, never a signal.
///
/// Inside each copy of the body the variable is bound in `parameters`, so
/// it resolves wherever a parameter does -- general expressions and the
/// constant grammar of select bounds alike -- and `next_rd[j +: 4]` with
/// `j` bound to 8 is simply the constant part-select `next_rd[11:8]`.
///
/// Restrictions, each rejected with its reason rather than approximated:
///
/// * The variable must be declared `integer` and assigned by the loop's
///   own `i = ...` start and step (not `i++`/`i += 1`, not a loop-local
///   `int i`). The body can't assign it, and it can't be read outside a
///   loop -- so its value after the loop, which v1 doesn't track, is never
///   observable. A nested loop can't reuse an enclosing loop's variable.
/// * Its value must stay in `0 .. 2^31` at every step. Verilog's `integer`
///   is signed and v1's constants are unsigned; in that range the two read
///   the same.
/// * For the same reason, a subtraction of two constants that goes
///   negative anywhere in the loop -- `i - 1` on the iteration where `i`
///   is 0 -- is rejected: Verilog would compare, shift or extend it as the
///   negative `integer` it is, and v1 as a large unsigned number.
fn lower_for(
    for_loop: &sv_parser::LoopStatementFor,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    let (_keyword, header, body) = &for_loop.nodes;
    let (init, _, cond, _, step) = &header.nodes.1;

    let Some(sv_parser::ForInitialization::ListOfVariableAssignments(init)) = init else {
        return Err(
            "a `for` loop must start by assigning an `integer` variable in v1 (`for (i = 0; \
             ...)`) -- a loop-local declaration (`for (int i = 0; ...)`) or an empty start is \
             not supported"
                .to_string(),
        );
    };
    let &[init] = init.nodes.0.contents().as_slice() else {
        return Err(
            "a `for` loop with more than one start assignment is not supported in v1".to_string(),
        );
    };
    let var = loop_variable(&init.nodes.0, tree, module)?;

    let cond = cond
        .as_ref()
        .ok_or("a `for` loop without a condition never ends, so it can't be unrolled")?;
    let step = step
        .as_ref()
        .ok_or("a `for` loop without a step is not supported in v1")?;
    let &[step] = step.nodes.0.contents().as_slice() else {
        return Err(
            "a `for` loop with more than one step assignment is not supported in v1".to_string(),
        );
    };
    let sv_parser::ForStepAssignment::OperatorAssignment(step) = step else {
        return Err(format!(
            "a `for` loop step must be written `{var} = ...` in v1 (not `{var}++`/`{var}--`)"
        ));
    };
    let operator = symbol_text(&step.nodes.1, tree).ok_or("loop step operator unreadable")?;
    if operator != "=" {
        return Err(format!(
            "a `for` loop step must be written `{var} = ...` in v1 (not `{operator}`)"
        ));
    }
    if loop_variable(&step.nodes.0, tree, module)? != var {
        return Err(format!(
            "a `for` loop's step must assign its own variable, '{var}'"
        ));
    }

    let mut value = loop_control(&init.nodes.2, "start value", tree, module)?;
    let mut unrolled = Vec::new();
    let mut iterations = 0;
    loop {
        let mut bound = module.parameters.clone();
        bound.insert(var.to_string(), (value, 32));
        let inner = Ctx {
            parameters: &bound,
            ..*module
        };

        if loop_control(cond, "condition", tree, &inner)? == 0 {
            break;
        }
        iterations += 1;
        if iterations > MAX_LOOP_ITERATIONS {
            return Err(format!(
                "a `for` loop over '{var}' runs more than {MAX_LOOP_ITERATIONS} times; v1 \
                 unrolls loops, and stops here rather than lowering one that may never end"
            ));
        }

        let stmts = lower_statement_or_null(body, tree, &inner)?;
        for stmt in &stmts {
            let mut underflow = None;
            stmt.visit_exprs(&mut |e| {
                if underflow.is_none() {
                    underflow = constant_underflow(e);
                }
            });
            if let Some((lhs, rhs)) = underflow {
                return Err(negative_in_loop(
                    lhs,
                    rhs,
                    &format!("its body (where {var} = {value})"),
                ));
            }
        }
        unrolled.extend(stmts);

        value = loop_control(&step.nodes.2, "step", tree, &inner)?;
    }
    Ok(unrolled)
}

/// The `integer` variable a `for` loop's start or step assigns.
fn loop_variable<'a>(
    lvalue: &'a sv_parser::VariableLvalue,
    tree: &'a SyntaxTree,
    module: &Ctx,
) -> Result<&'a str, String> {
    let plain = matches!(lvalue, sv_parser::VariableLvalue::Identifier(_))
        && match unwrap_node!(lvalue, Select) {
            Some(RefNode::Select(select)) => {
                select.nodes.0.is_none()
                    && select.nodes.1.nodes.0.is_empty()
                    && select.nodes.2.is_none()
            }
            _ => true,
        };
    if !plain {
        return Err("a `for` loop must assign a plain `integer` variable in v1".to_string());
    }
    let ident =
        unwrap_node!(lvalue, SimpleIdentifier).ok_or("loop variable identifier unreadable")?;
    let name = ident_str(ident, tree).ok_or("loop variable identifier unreadable")?;
    if module.parameters.contains_key(name) {
        return Err(format!(
            "'{name}' is already the variable of an enclosing `for` loop -- an inner loop \
             reusing it would change how many times the outer one runs, which v1 doesn't \
             support"
        ));
    }
    if !module.integers.contains(name) {
        return Err(format!(
            "'{name}' is used as a `for` loop variable but isn't declared `integer` -- v1 \
             supports only `integer` loop variables"
        ));
    }
    Ok(name)
}

/// Evaluates a `for` loop's start value, condition or step to the constant
/// it must be. See `lower_for` for the range it has to stay in, and why.
fn loop_control(
    expr: &sv_parser::Expression,
    what: &str,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<u64, String> {
    let lowered = lower_expr(expr, tree, module)?;
    let mut underflow = None;
    lowered.visit(&mut |e| {
        if underflow.is_none() {
            underflow = constant_underflow(e);
        }
    });
    if let Some((lhs, rhs)) = underflow {
        return Err(negative_in_loop(lhs, rhs, &format!("its {what}")));
    }
    let value = try_const_fold(&lowered).ok_or_else(|| {
        format!(
            "a `for` loop's {what} must be a compile-time constant in v1, since the loop is \
             unrolled while lowering -- this one reads a signal"
        )
    })?;
    if value >= 1 << 31 {
        return Err(format!(
            "a `for` loop's {what} evaluates to {value}, outside 0..2^31 -- v1 keeps loop \
             variables where reading an `integer` as signed or as unsigned gives the same number"
        ));
    }
    Ok(value)
}

/// A subtraction of two compile-time constants that goes below zero, as
/// its two operands.
fn constant_underflow(expr: &Expr) -> Option<(u64, u64)> {
    let Expr::Sub(lhs, rhs) = expr else {
        return None;
    };
    let (lhs, rhs) = (try_const_fold(lhs)?, try_const_fold(rhs)?);
    (lhs < rhs).then_some((lhs, rhs))
}

fn negative_in_loop(lhs: u64, rhs: u64, place: &str) -> String {
    format!(
        "a `for` loop computes {lhs} - {rhs} in {place}, which is negative -- Verilog does \
         `integer` arithmetic signed, and v1 evaluates constants unsigned, so the two would \
         disagree wherever the result is compared, shifted right or widened. Rejected rather \
         than guessed"
    )
}

fn integer_outside_loop(name: &str) -> String {
    format!(
        "'{name}' is an `integer`, which v1 supports only as a `for` loop variable, used \
         inside the loop it controls"
    )
}

/// The signal a procedural assignment writes, by name.
fn procedural_target(name: &str, module: &Ctx) -> Result<SignalId, String> {
    module.signal_id(name).ok_or_else(|| {
        if module.integers.contains(name) && module.parameters.contains_key(name) {
            format!(
                "a `for` loop's body assigns its own variable '{name}', which v1 doesn't \
                 support -- the loop is unrolled with '{name}' fixed on each iteration"
            )
        } else if module.integers.contains(name) {
            integer_outside_loop(name)
        } else {
            format!("assignment target '{name}' is not a known signal")
        }
    })
}

fn lower_seq_block(seq: &SeqBlock, tree: &SyntaxTree, module: &Ctx) -> Result<Vec<Stmt>, String> {
    let mut out = Vec::new();
    for stmt in &seq.nodes.3 {
        out.extend(lower_statement_or_null(stmt, tree, module)?);
    }
    Ok(out)
}

/// `else if` chains need no new IR: `if (c1) s1 else if (c2) s2 else s3`
/// lowers to the same nested `Stmt::If` a hand-written
/// `if (c1) s1 else begin if (c2) s2 else s3 end` would -- built by
/// folding `cond_stmt.nodes.4`'s `else if` clauses onto the final `else`
/// (`nodes.5`) from the last clause backward, then wrapping the first
/// `if` around the result.
fn lower_if(
    cond_stmt: &ConditionalStatement,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Stmt, String> {
    // A condition is self-determined: tested at its own width, so
    // `if (a + b)` is false when the sum wraps to zero. See `width`.
    let cond = width::self_determined(
        lower_cond_predicate(&cond_stmt.nodes.2.nodes.1, tree, module)?,
        module,
    )?;
    let then_branch = lower_statement_or_null(&cond_stmt.nodes.3, tree, module)?;

    let mut else_branch = match &cond_stmt.nodes.5 {
        Some((_else_kw, stmt)) => lower_statement_or_null(stmt, tree, module)?,
        None => Vec::new(),
    };
    for (_else_kw, _if_kw, paren, stmt) in cond_stmt.nodes.4.iter().rev() {
        let elseif_cond =
            width::self_determined(lower_cond_predicate(&paren.nodes.1, tree, module)?, module)?;
        let elseif_then = lower_statement_or_null(stmt, tree, module)?;
        else_branch = vec![Stmt::If {
            cond: elseif_cond,
            then_branch: elseif_then,
            else_branch,
        }];
    }

    Ok(Stmt::If {
        cond,
        then_branch,
        else_branch,
    })
}

/// Takes a bare `CondPredicate` (not `Paren<CondPredicate>`) since it's
/// shared between `if`'s condition (parenthesized: `if (c) ...`) and the
/// ternary operator's (not: `c ? a : b`) -- callers slice off the `Paren`
/// wrapper themselves when they have one.
fn lower_cond_predicate(
    cond_predicate: &sv_parser::CondPredicate,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    let cond_predicate_node = unwrap_node!(cond_predicate, Expression)
        .ok_or("condition is not a plain expression (cond patterns are not supported in v1)")?;
    let RefNode::Expression(cond_expr) = cond_predicate_node else {
        unreachable!("unwrap_node! guarantees the requested variant");
    };
    lower_expr(cond_expr, tree, module)
}

/// `casez`/`casex` share `case`'s grammar (`CaseStatementNormal`, just a
/// different `CaseKeyword`). The kernel is 2-state only (decisions.md
/// D6), so the part of real `casez`/`casex` semantics that treats an
/// *unknown* (x/z) selector bit as a wildcard can never actually trigger
/// here -- a 2-state value has no x/z bits to begin with. What's left,
/// and what this lowers, is wildcard bits written directly into a case
/// *item*'s literal (`8'b1010????`): each such item becomes
/// `CaseValue::Wildcard` (see `lower_case_value`); everything else
/// (including every item under plain `case`) is exact-match, unchanged
/// from before. `inside`/pattern-matching case forms
/// (`CaseStatement::Matches`/`Inside`) aren't supported.
fn lower_case(
    case: &sv_parser::CaseStatement,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Stmt, String> {
    let sv_parser::CaseStatement::Normal(normal) = case else {
        return Err("`inside`/pattern-matching case forms are not supported in v1".to_string());
    };

    let wildcard_mode = !matches!(normal.nodes.1, sv_parser::CaseKeyword::Case(_));

    let selector = lower_expr(&normal.nodes.2.nodes.1.nodes.0, tree, module)?;

    let mut arms = Vec::new();
    let mut default = Vec::new();
    let items = std::iter::once(&normal.nodes.3).chain(normal.nodes.4.iter());
    for item in items {
        match item {
            sv_parser::CaseItem::NonDefault(nd) => {
                let values = nd
                    .nodes
                    .0
                    .contents()
                    .into_iter()
                    .map(|item_expr| {
                        lower_case_value(&item_expr.nodes.0, tree, module, wildcard_mode)
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let body = lower_statement_or_null(&nd.nodes.2, tree, module)?;
                arms.push((values, body));
            }
            sv_parser::CaseItem::Default(d) => {
                default = lower_statement_or_null(&d.nodes.2, tree, module)?;
            }
        }
    }

    // IEEE 1800 §12.5: the selector and every item are compared at the
    // width of the widest of them all. That matters two ways. A selector
    // like `a + b` has to be computed at that width -- keeping a carry
    // when an item is wider, dropping it when none is (see `width`). And
    // a wildcard item narrower than the rest is *zero-extended*, so the
    // bits above it must be zero in the selector: `8'b1??` against a
    // 16-bit selector only matches when bits 3 through 15 are clear. Its
    // care mask used to stop at the digits written, which ignored those
    // bits instead.
    let mut exprs = vec![selector];
    let mut wildcard_width = 0;
    for (values, _) in &arms {
        for (value, item_width) in values {
            match value {
                CaseValue::Exact(expr) => exprs.push(expr.clone()),
                CaseValue::Wildcard { .. } => {
                    wildcard_width = wildcard_width.max(item_width.unwrap_or(0));
                }
            }
        }
    }
    let (mut prepared, joint_width) = width::jointly(exprs, wildcard_width, module)?;
    let mut prepared = prepared.drain(..);
    let selector = prepared
        .next()
        .expect("the selector was the first expression");

    let joint_mask = mask_to(u64::MAX, joint_width);
    let arms = arms
        .into_iter()
        .map(|(values, body)| {
            let values = values
                .into_iter()
                .map(|(value, item_width)| match value {
                    CaseValue::Exact(_) => {
                        CaseValue::Exact(prepared.next().expect("one prepared expression per item"))
                    }
                    CaseValue::Wildcard { value, care_mask } => {
                        let own = mask_to(u64::MAX, item_width.unwrap_or(joint_width));
                        CaseValue::Wildcard {
                            value,
                            care_mask: care_mask | (joint_mask & !own),
                        }
                    }
                })
                .collect();
            CaseArm { values, body }
        })
        .collect();

    Ok(Stmt::Case {
        selector,
        arms,
        default,
    })
}

/// The low `width` bits of `value`.
fn mask_to(value: u64, width: u32) -> u64 {
    if width >= 64 {
        value
    } else {
        value & ((1u64 << width) - 1)
    }
}

/// Lowers one `casez`/`casex` (or plain `case`) item value. When
/// `wildcard_mode` is set and the item is literally a binary literal
/// (`8'b1010????`), parses it wildcard-aware via `lower_wildcard_binary`;
/// otherwise falls back to plain `lower_expr` (exact match) -- covering
/// both plain `case` entirely, and any `casez`/`casex` item that happens
/// not to be a binary literal (a decimal/hex value with no wildcard bits
/// is still valid there, just always an exact match).
fn lower_case_value(
    expr: &sv_parser::Expression,
    tree: &SyntaxTree,
    module: &Ctx,
    wildcard_mode: bool,
) -> Result<(CaseValue, Option<u32>), String> {
    if wildcard_mode {
        if let Some(binary) = as_binary_number(expr) {
            let width = lower_size(&binary.nodes.0, tree)?;
            let (value, care_mask) = lower_wildcard_binary(binary, tree, width)?;
            return Ok((CaseValue::Wildcard { value, care_mask }, Some(width)));
        }
    }
    Ok((CaseValue::Exact(lower_expr(expr, tree, module)?), None))
}

fn as_binary_number(expr: &sv_parser::Expression) -> Option<&sv_parser::BinaryNumber> {
    let sv_parser::Expression::Primary(primary) = expr else {
        return None;
    };
    let sv_parser::Primary::PrimaryLiteral(lit) = &**primary else {
        return None;
    };
    let sv_parser::PrimaryLiteral::Number(number) = &**lit else {
        return None;
    };
    let sv_parser::Number::IntegralNumber(integral) = &**number else {
        return None;
    };
    let sv_parser::IntegralNumber::BinaryNumber(binary) = &**integral else {
        return None;
    };
    Some(binary)
}

/// Parses a (possibly wildcard-containing) binary literal digit-by-digit
/// into a `(value, care_mask)` pair -- `u64::from_str_radix`, used for
/// plain binary literals elsewhere in this frontend, rejects `?`/`x`/`z`
/// characters outright, so wildcard literals need their own parser rather
/// than reusing `lower_number`.
fn lower_wildcard_binary(
    binary: &sv_parser::BinaryNumber,
    tree: &SyntaxTree,
    width: u32,
) -> Result<(u64, u64), String> {
    let text = locate_text(&binary.nodes.2.nodes.0, tree)?;
    let digits = strip_underscores(text);

    let mut value: u64 = 0;
    let mut care_mask: u64 = 0;
    for ch in digits.chars() {
        value <<= 1;
        care_mask <<= 1;
        match ch {
            '0' => {
                care_mask |= 1;
            }
            '1' => {
                value |= 1;
                care_mask |= 1;
            }
            '?' | 'z' | 'Z' | 'x' | 'X' => {}
            other => {
                return Err(format!(
                    "unexpected character '{other}' in binary literal '{digits}'"
                ))
            }
        }
    }
    // A literal with fewer digits than its width (`8'b1??`) is zero-extended
    // to it, so the bits the digits don't reach are zeros that must match --
    // not don't-cares. Wildcards only ever come from `?`, `x` or `z` digits
    // actually written.
    let written = u32::try_from(digits.len()).unwrap_or(u32::MAX);
    if written < width {
        care_mask |= mask_to(u64::MAX, width) & !mask_to(u64::MAX, written);
    }
    Ok((value, care_mask))
}

fn lower_nonblocking_assign(
    assign: &NonblockingAssignment,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    lower_procedural_assign(&assign.nodes.0, &assign.nodes.3, false, tree, module)
}

/// Lowers a *blocking* assignment (`x = value;`). Only the plain `=` form
/// is accepted: sv-parser routes `=` and the compound operators
/// (`+=`, `<<=`, ...) through the same `OperatorAssignment` node, and a
/// compound one is rejected rather than silently treated as a plain
/// assignment, which would discard the read-modify part entirely.
fn lower_blocking_assign(
    assign: &sv_parser::BlockingAssignment,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    let sv_parser::BlockingAssignment::OperatorAssignment(op_assign) = assign else {
        return Err(
            "this blocking assignment form is not supported in v1 (no delay or event control \
             on the assignment itself)"
                .to_string(),
        );
    };
    let operator = symbol_text(&op_assign.nodes.1, tree).ok_or("assignment operator unreadable")?;
    if operator != "=" {
        return Err(format!(
            "compound assignment '{operator}' is not supported in v1 -- write it out as \
             `x = x {} ...;`",
            operator.trim_end_matches('=')
        ));
    }
    lower_procedural_assign(&op_assign.nodes.0, &op_assign.nodes.2, true, tree, module)
}

/// Shared body for both procedural assignment kinds. They differ only in
/// *when* the write lands (see `ictus_ir::Stmt::BlockingAssign`), never in
/// what a target may look like, so target resolution -- concatenation,
/// array element, bit range, or plain signal -- is written once here and
/// the `blocking` flag only picks which `Stmt` comes out.
fn lower_procedural_assign(
    lvalue: &sv_parser::VariableLvalue,
    value_expr: &sv_parser::Expression,
    blocking: bool,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    // A concatenation target (`{a, b} <= x;`) is its own `VariableLvalue`
    // variant (`Lvalue`, wrapping a brace-list of lvalues), not just an
    // identifier with an unusual `Select` -- checked separately, and
    // first, because the identifier-based checks below would otherwise
    // deep-search *past* this and silently match `a` alone, discarding
    // `b` and the split-assignment semantics entirely. Handled by
    // `lower_concat_target_assign`, which splits it into one statement
    // per part rather than needing new IR.
    if let sv_parser::VariableLvalue::Lvalue(concat) = lvalue {
        let value = lower_expr(value_expr, tree, module)?;
        return lower_concat_target_assign(concat, value, blocking, tree, module);
    }

    let lhs_ident = unwrap_node!(lvalue, SimpleIdentifier)
        .ok_or("assignment target is not a simple identifier")?;
    let target_name = ident_str(lhs_ident, tree).ok_or("assignment target unreadable")?;
    let target = procedural_target(target_name, module)?;

    // Writing an array element (`mem[i] <= v;`) addresses a chosen
    // element rather than a bit range of a fixed signal, so it's its own
    // statement -- see `ictus_ir::Stmt::ArrayAssign`.
    if module.signals[target].depth.is_some() {
        let select = unwrap_node!(lvalue, Select)
            .and_then(|node| match node {
                RefNode::Select(select) => Some(select),
                _ => None,
            })
            .ok_or_else(|| format!("array '{target_name}' is written without an index"))?;
        let Expr::ArrayRead { array, index } = lower_array_index(select, target, tree, module)?
        else {
            unreachable!("lower_array_index always returns an ArrayRead");
        };
        let index = width::self_determined(*index, module)?;
        let element_width = module.signals[target].width;
        let value =
            width::for_assignment(lower_expr(value_expr, tree, module)?, element_width, module)?;
        return Ok(vec![if blocking {
            Stmt::BlockingArrayAssign {
                array,
                index,
                value,
            }
        } else {
            Stmt::ArrayAssign {
                array,
                index,
                value,
            }
        }]);
    }

    let target_range = lower_select_target_range(lvalue, target_name, target, tree, module)?;

    // Sized against what is actually written: the selected bits, or the
    // whole signal. See `width`.
    let written_width = match target_range {
        Some((msb, lsb)) => msb - lsb + 1,
        None => module.signals[target].width,
    };
    let value =
        width::for_assignment(lower_expr(value_expr, tree, module)?, written_width, module)?;

    Ok(vec![if blocking {
        Stmt::BlockingAssign {
            target,
            target_range,
            value,
        }
    } else {
        Stmt::NonBlockingAssign {
            target,
            target_range,
            value,
        }
    }])
}

/// Lowers `{a, b[3:0], ...} <= value;` -- a concatenation used as a
/// non-blocking assignment target (picorv32 does this for its
/// instruction-decode registers, e.g. `{mem_rdata_q[31:25],
/// mem_rdata_q[11:7]} <= {...};`) -- into one plain
/// `Stmt::NonBlockingAssign` per part, each writing the slice of `value`
/// that lines up with that part's position in the concatenation: the
/// *leftmost* part gets the most-significant bits, exactly like a
/// concatenation *expression* packs its parts (see `lower_concatenation`
/// and `ictus_ir::Expr::Concat`'s doc comment) -- just run in reverse,
/// unpacking instead of packing. No new IR needed: each part's slice is
/// expressed by wrapping the (shared, cloned) `value` expression in an
/// `Expr::Select` for that part's bit range -- correct because a
/// non-blocking assignment's right-hand side has no side effects to
/// worry about duplicating, just a value the kernel re-reads once per
/// part at commit time. The blocking form (`{a, b} = value;`) shares this,
/// but its copies are evaluated *between* the parts' writes, so it is
/// rejected when that would be visible (see the check below; found
/// against Icarus with `{x, y} = {y, x};`). Each part must itself be a plain identifier, with
/// an optional *constant* bit-select/part-select (reusing
/// `lower_select_target_range`, the same restriction a non-concatenation
/// select target has) -- a nested concatenation, streaming concatenation,
/// or assignment-pattern part is rejected, not guessed at.
/// (target signal, optional constant select range, this part's width).
type ConcatTargetPart = (SignalId, Option<(u32, u32)>, u32);

fn lower_concat_target_assign(
    concat: &sv_parser::VariableLvalueLvalue,
    value: Expr,
    blocking: bool,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Stmt>, String> {
    let parts = concat.nodes.0.nodes.1.contents();
    if parts.is_empty() {
        return Err(
            "an empty concatenation `{}` is not supported in v1 as an assignment target"
                .to_string(),
        );
    }

    let mut resolved: Vec<ConcatTargetPart> = Vec::with_capacity(parts.len());
    for part in parts {
        if !matches!(part, sv_parser::VariableLvalue::Identifier(_)) {
            return Err(
                "a concatenation assignment target may only contain plain signals or \
                 constant bit-selects/part-selects in v1 -- nested concatenation, streaming \
                 concatenation, and assignment-pattern parts are not supported"
                    .to_string(),
            );
        }
        let ident = unwrap_node!(part, SimpleIdentifier)
            .ok_or("concatenation assignment target part is not a simple identifier")?;
        let name =
            ident_str(ident, tree).ok_or("concatenation assignment target part unreadable")?;
        let target = procedural_target(name, module)?;
        // Without this, `mem[0]` would be taken as bit 0 of the array
        // signal rather than as an element of it.
        if module.signals[target].depth.is_some() {
            return Err(format!(
                "array element '{name}[...]' as part of a concatenation assignment target is \
                 not supported in v1 -- assign the element on its own"
            ));
        }
        let target_range = lower_select_target_range(part, name, target, tree, module)?;
        let width = target_range
            .map(|(msb, lsb)| msb - lsb + 1)
            .unwrap_or(module.signals[target].width);
        resolved.push((target, target_range, width));
    }

    // Each part below gets its own copy of `value`, evaluated when that
    // part's statement runs. For a non-blocking assignment every copy is
    // evaluated before any write lands, so they all agree. For a blocking
    // one, each part is written before the next part's copy is evaluated
    // -- so if the value reads a signal an earlier part writes, a later
    // part sees the new value instead of the one Verilog evaluated once,
    // up front: `{x, y} = {y, x};` would set both to `y`. Only the last
    // part can't affect a later one, so it's exempt.
    if blocking {
        for (target, _, _) in &resolved[..resolved.len() - 1] {
            if value.reads(*target) {
                let name = &module.signals[*target].name;
                return Err(format!(
                    "a blocking assignment to a concatenation whose right-hand side reads \
                     '{name}', which an earlier part of the target writes, is not supported in \
                     v1 -- Verilog evaluates the right-hand side once, before any part is \
                     written, and v1 writes the parts one at a time. Assign the value to a \
                     temporary first, or use `<=`"
                ));
            }
        }
    }

    let mut shift: u32 = resolved.iter().map(|(_, _, width)| width).sum();

    // The value is sized against the *whole* target, before it is split:
    // `{cout, sum} <= a + b` with 8-bit `a` and `b` adds at 9 bits, and the
    // carry lands in `cout`. Sizing each slice on its own would compute the
    // sum at 8 bits and lose it. See `width`.
    let value = width::for_assignment(value, shift, module)?;

    let mut stmts = Vec::with_capacity(resolved.len());
    for (target, target_range, width) in resolved {
        let msb = shift - 1;
        let lsb = shift - width;
        shift -= width;
        let part_value = Expr::Select {
            base: Box::new(value.clone()),
            msb,
            lsb,
        };
        stmts.push(if blocking {
            Stmt::BlockingAssign {
                target,
                target_range,
                value: part_value,
            }
        } else {
            Stmt::NonBlockingAssign {
                target,
                target_range,
                value: part_value,
            }
        });
    }
    Ok(stmts)
}

/// Lowers `assign target = expr;` (the `Net`-targeted form -- `assign`ing
/// to a `reg`/variable via `ContinuousAssignVariable` is legal SV but
/// rare and not lowered in v1). Only handles a single plain-identifier
/// target: `assign a = x, b = y;` (comma-joined multiple assignments)
/// isn't supported -- `NetAssignment` is found via a subtree search
/// rather than hand-decoding `ListOfNetAssignments`' `List<Symbol,
/// NetAssignment>` wrapper, so a comma-joined statement would silently
/// only lower its first assignment; that's an acceptable v1 gap since
/// it's an unusual style, not a silent-wrong-*value* bug like the ones
/// this frontend's tests specifically guard against. Bit-select and
/// concatenation targets (`assign {a,b} = x;`) are explicitly rejected,
/// not just undocumented gaps -- see the `NetLvalue::Lvalue` check below.
/// Rejects a *variable* declaration carrying an initializer (`reg x =
/// 0;`). This looks like the net form `lower_net_decl_assigns` handles
/// and means something entirely different: a net initializer is a
/// continuous assignment that drives the net for the whole simulation,
/// while a variable initializer runs **once**, before time zero, and the
/// variable is free to change afterwards. Lowering it as a continuous
/// assignment would pin the variable to its initial value forever.
///
/// v1 has no initialization phase to run it in -- every signal starts at
/// 0 -- so this is rejected rather than either mis-lowered or quietly
/// ignored. Quietly ignoring it would be right only for `= 0` and
/// silently wrong for anything else, and "silently wrong for some inputs"
/// is the failure this whole area of the frontend just got bitten by
/// (docs/decisions.md D25).
/// Whether a variable declaration declares `integer`s -- which v1 supports
/// only as `for` loop variables (see `Ctx`) -- rather than ordinary `reg`/
/// `logic`/`bit` signals. Every other data type is rejected. Until this
/// check existed, a declaration's type was never looked at: its width came
/// from a packed range if it had one and was 1 bit otherwise, so `integer
/// i;` and `int n;` were silently 1-bit unsigned signals.
fn is_integer_declaration(var: &sv_parser::DataDeclarationVariable) -> Result<bool, String> {
    use sv_parser::{DataType, DataTypeOrImplicit, IntegerAtomType};
    match &var.nodes.3 {
        DataTypeOrImplicit::ImplicitDataType(_) => Ok(false),
        DataTypeOrImplicit::DataType(data_type) => match &**data_type {
            DataType::Vector(_) => Ok(false),
            DataType::Atom(atom) => match &atom.nodes.0 {
                IntegerAtomType::Integer(_) => Ok(true),
                _ => Err(
                    "`int`, `byte`, `shortint`, `longint` and `time` variables are not \
                     supported in v1 (only `integer`, as a `for` loop variable)"
                        .to_string(),
                ),
            },
            _ => Err(
                "this variable data type is not supported in v1 (only `reg`/`logic`/`bit` \
                 vectors, and `integer` as a `for` loop variable)"
                    .to_string(),
            ),
        },
    }
}

fn reject_variable_initializer(
    var: &sv_parser::DataDeclarationVariable,
    tree: &SyntaxTree,
) -> Result<(), String> {
    for node in var.into_iter() {
        if let RefNode::VariableDeclAssignmentVariable(decl) = node {
            if decl.nodes.2.is_some() {
                let name = unwrap_node!(&decl.nodes.0, SimpleIdentifier)
                    .and_then(|n| ident_str(n, tree))
                    .unwrap_or("<unreadable>");
                return Err(format!(
                    "variable '{name}' is declared with an initializer (`reg {name} = ...;`), \
                     which v1 doesn't support -- unlike a net initializer (`wire {name} = ...;`, \
                     a continuous assignment) this runs once before time zero, and this kernel \
                     has no initialization phase to run it in"
                ));
            }
        }
    }
    Ok(())
}

/// Lowers the *initializer* on a net declaration -- `wire mem_done =
/// resetn && ...;` -- into the same `ictus_ir::Assign` a standalone
/// `assign mem_done = ...;` produces. IEEE 1800 defines the two forms as
/// exactly equivalent, and picorv32 uses the declaration form far more
/// (59 of them against 43 standalone `assign` statements), so a frontend
/// that handles only the standalone form leaves most of a real design's
/// combinational logic undriven.
///
/// That is what happened: these were silently dropped, the wires existed
/// and read as 0 forever, and the design still *lowered* and *ran* --
/// producing a plausible, wrong answer rather than an error. See
/// docs/decisions.md D25; it is the reason the module-item walk now
/// rejects declaration forms it doesn't handle instead of ignoring them.
///
/// One declaration may declare several nets (`wire a = x, b = y;`), so
/// this returns a `Vec` and walks the real `List<Symbol,
/// NetDeclAssignment>` rather than subtree-searching for a single node
/// the way `lower_continuous_assign` does -- searching would silently
/// lower only the first, which is precisely the failure being fixed here.
/// Nets without an initializer are the ordinary case and are skipped:
/// they were already turned into signals by the earlier declaration walk.
fn lower_net_decl_assigns(
    net: &sv_parser::NetDeclarationNetType,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Vec<Assign>, String> {
    let mut assigns = Vec::new();
    for decl in net.nodes.5.nodes.0.contents() {
        let Some((_equals, value_expr)) = &decl.nodes.2 else {
            continue;
        };
        let ident = unwrap_node!(&decl.nodes.0, SimpleIdentifier)
            .ok_or("net declaration name is not a simple identifier")?;
        let name = ident_str(ident, tree).ok_or("net declaration name unreadable")?;
        let target = module
            .signal_id(name)
            .ok_or_else(|| format!("net '{name}' is not a known signal"))?;
        // Same restriction as `lower_continuous_assign`'s: `ictus_ir::Assign`
        // names one whole signal, with no element index to carry.
        if module.signals[target].depth.is_some() {
            return Err(format!(
                "net '{name}' is an array declared with an initializer, which v1 doesn't support"
            ));
        }
        assigns.push(Assign {
            target,
            value: width::for_assignment(
                lower_expr(value_expr, tree, module)?,
                module.signals[target].width,
                module,
            )?,
        });
    }
    Ok(assigns)
}

fn lower_continuous_assign(
    net: &ContinuousAssignNet,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Assign, String> {
    let assignment_node =
        unwrap_node!(net, NetAssignment).ok_or("assign statement has no assignment")?;
    let RefNode::NetAssignment(assignment) = assignment_node else {
        unreachable!("unwrap_node! guarantees the requested variant");
    };

    // Same reasoning as lower_nonblocking_assign's identical check: a
    // concatenation target is its own NetLvalue variant, not something
    // the identifier/Select checks below would otherwise catch.
    if let sv_parser::NetLvalue::Lvalue(_) = &assignment.nodes.0 {
        return Err(
            "assign target is a concatenation (`assign {a, b} = ...`), which v1 doesn't support as a write target"
                .to_string(),
        );
    }

    let lhs_ident = unwrap_node!(&assignment.nodes.0, SimpleIdentifier)
        .ok_or("assign target is not a simple identifier")?;
    let target_name = ident_str(lhs_ident, tree).ok_or("assign target unreadable")?;
    // Continuous assignment (`ictus_ir::Assign`) has no partial-write
    // representation -- unlike non-blocking assignment, it's not deferred
    // to a commit phase, so read-modify-write would need to happen inline
    // against `Simulation::settle_combinational`'s single pass, which
    // isn't implemented. A constant bit-select/part-select target is
    // therefore still rejected here, even though it's now accepted for
    // `<=`.
    let target = module
        .signal_id(target_name)
        .ok_or_else(|| format!("assign target '{target_name}' is not a known signal"))?;
    if lower_select_target_range(&assignment.nodes.0, target_name, target, tree, module)?.is_some() {
        return Err(format!(
            "assign target '{target_name}' uses a bit-select/part-select, which v1 doesn't support as a continuous-assignment write target (only for non-blocking `<=`)"
        ));
    }
    // Same reasoning as the bit-select case just above: `ictus_ir::Assign`
    // names one whole signal, with no element index to carry, and
    // `settle_combinational` has no commit phase to resolve one in.
    if module.signals[target].depth.is_some() {
        return Err(format!(
            "assign target '{target_name}' is an array element, which v1 doesn't support as a \
             continuous-assignment write target (only for non-blocking `<=`)"
        ));
    }

    let value = width::for_assignment(
        lower_expr(&assignment.nodes.2, tree, module)?,
        module.signals[target].width,
        module,
    )?;

    Ok(Assign { target, value })
}

/// Takes the concrete `Expression` type (not a `RefNode`) deliberately:
/// when a `RefNode::Expression` is constructed by hand (as opposed to
/// coming from the tree walker itself), it does *not* auto-flatten into
/// standalone `ExpressionBinary`/`ExpressionUnary` nodes the way
/// walker-produced nodes do -- matching on the concrete enum's own
/// variants directly sidesteps that ambiguity entirely instead of trying
/// to pattern-match an inconsistently-shaped `RefNode`.
fn lower_expr(
    expr: &sv_parser::Expression,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    use sv_parser::Expression as E;
    match expr {
        E::Primary(primary) => lower_primary(primary, tree, module),
        E::Unary(unary) => {
            let op_text = symbol_text(&unary.nodes.0, tree).ok_or("unary operator unreadable")?;
            let operand = lower_primary(&unary.nodes.2, tree, module)?;
            match op_text {
                "!" => Ok(Expr::Not(Box::new(operand))),
                // Unary minus is two's-complement negation: exactly
                // `0 - x`, with the zero taking the operand's width so the
                // result's self-determined width is the operand's (see
                // `expr_width`'s arithmetic arm). No new IR variant -- it
                // is subtraction, and shares subtraction's evaluation
                // exactly, including how the kernel wraps it on a `u64`.
                "-" => {
                    let width = expr_width(&operand, module)?;
                    // The zero takes the operand's signedness too, or
                    // `-$signed(x)` would be a signed operand subtracted
                    // from an unsigned zero -- which `width` rejects as
                    // mixed -- when it is simply a signed negation.
                    let zero = Expr::Literal { value: 0, width };
                    let zero = if width::is_signed(&operand) {
                        Expr::Signed(Box::new(zero), width)
                    } else {
                        zero
                    };
                    Ok(Expr::Sub(Box::new(zero), Box::new(operand)))
                }
                // Unary plus changes nothing.
                "+" => Ok(operand),
                "~" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::BitwiseNot(Box::new(operand), width))
                }
                "&" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::ReduceAnd(Box::new(operand), width))
                }
                "|" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::ReduceOr(Box::new(operand), width))
                }
                "^" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::ReduceXor(Box::new(operand), width))
                }
                // Reduction NAND/NOR/XNOR are just the corresponding
                // reduction op composed with a 1-bit BitwiseNot -- no
                // dedicated Expr variant needed (see their doc comments in
                // ictus_ir).
                "~&" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::BitwiseNot(
                        Box::new(Expr::ReduceAnd(Box::new(operand), width)),
                        1,
                    ))
                }
                "~|" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::BitwiseNot(
                        Box::new(Expr::ReduceOr(Box::new(operand), width)),
                        1,
                    ))
                }
                "~^" | "^~" => {
                    let width = expr_width(&operand, module)?;
                    Ok(Expr::BitwiseNot(
                        Box::new(Expr::ReduceXor(Box::new(operand), width)),
                        1,
                    ))
                }
                other => Err(format!("unsupported unary operator '{other}'")),
            }
        }
        E::Binary(binary) => lower_binary_chain(binary, tree, module),
        E::ConditionalExpression(ternary) => {
            let cond = lower_cond_predicate(&ternary.nodes.0, tree, module)?;
            let then_val = lower_expr(&ternary.nodes.3, tree, module)?;
            let else_val = lower_expr(&ternary.nodes.5, tree, module)?;
            Ok(Expr::Ternary {
                cond: Box::new(cond),
                then_val: Box::new(then_val),
                else_val: Box::new(else_val),
            })
        }
        other => Err(format!("expression form not supported in v1: {other:?}")),
    }
}

/// Verilog's binary operator precedence, tighter-binding first. Only
/// relative order matters. `?:` is deliberately absent: it binds looser
/// than every operator here, which is what lets `lower_binary_chain`
/// treat a trailing ternary as ending the chain rather than as one more
/// operator in it.
fn precedence(op: &str) -> u8 {
    match op {
        "**" => 11,
        "*" | "/" | "%" => 10,
        "+" | "-" => 9,
        "<<" | ">>" | "<<<" | ">>>" => 8,
        "<" | "<=" | ">" | ">=" => 7,
        "==" | "!=" | "===" | "!==" => 6,
        "&" => 5,
        "^" | "^~" | "~^" => 4,
        "|" => 3,
        "&&" => 2,
        "||" => 1,
        // An operator this frontend doesn't support at all. Its position
        // can't change the outcome -- every pairing is ultimately built by
        // `apply_binary_op`, which rejects it wherever it lands -- so it
        // gets the loosest binding and produces that error rather than a
        // second, worse one from here.
        _ => 0,
    }
}

/// Lowers a chain of binary operators, re-associating it by real Verilog
/// precedence.
///
/// **This is a correction to `sv-parser`, not just a convenience.** The
/// parser returns a binary expression as a right-leaning chain in source
/// order -- `a == b && c == d` arrives as `Eq(a, And(b, Eq(c, d)))`, i.e.
/// `a == (b && (c == d))` -- with no precedence applied. Lowering that
/// shape literally computes a different value than Verilog specifies:
/// picorv32's instruction decoder is full of
/// `rdata[14:12] == 3'b001 && rdata[31:25] == 7'b0000000`, which under the
/// literal reading decodes `addi` as a shift instruction. The design still
/// lowered and still ran; it just executed the wrong program, which is why
/// this was found by differential execution against Icarus rather than by
/// any amount of reading. See docs/decisions.md D25.
///
/// The chain is flattened into operands and operators and re-combined by
/// precedence climbing (all of these operators are left-associative, so
/// an operator of *equal* precedence on the stack is applied first --
/// which is what makes `a - b - c` mean `(a - b) - c` rather than
/// sv-parser's literal `a - (b - c)`).
///
/// This subsumes the narrower ternary correction that used to live here
/// (decisions.md D13): `?:` binds looser than every binary operator, so a
/// bare ternary can only ever *end* a chain, and everything to its left is
/// really its condition. `a > c ? a : c` therefore reassociates to
/// `(a > c) ? a : c` as a special case of the general rule rather than as
/// its own hand-written fix -- including the case the old code called out
/// as unhandled, where the outer operator also has to re-associate past
/// the ternary. A *parenthesized* ternary parses as
/// `Primary::MintypmaxExpression` instead and never reaches here.
fn lower_binary_chain(
    binary: &sv_parser::ExpressionBinary,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    use sv_parser::Expression as E;

    let mut operands = Vec::new();
    let mut ops: Vec<&str> = Vec::new();
    let mut current = binary;
    let tail = loop {
        operands.push(lower_expr(&current.nodes.0, tree, module)?);
        ops.push(symbol_text(&current.nodes.1, tree).ok_or("binary operator unreadable")?);
        match &current.nodes.3 {
            E::Binary(next) => current = &**next,
            other => break other,
        }
    };

    // A trailing ternary's own condition is the chain's last operand: in
    // `a == b && c ? x : y` the parser hands back `c` as the ternary's
    // condition, when really the condition is the whole `(a == b) && c`.
    let ternary = match tail {
        E::ConditionalExpression(t) => {
            operands.push(lower_cond_predicate(&t.nodes.0, tree, module)?);
            Some(&**t)
        }
        other => {
            operands.push(lower_expr(other, tree, module)?);
            None
        }
    };

    let mut remaining = operands.into_iter();
    let mut values = vec![remaining.next().expect("a chain has at least one operand")];
    let mut pending: Vec<&str> = Vec::new();
    for op in ops.iter().copied() {
        while pending
            .last()
            .is_some_and(|top| precedence(top) >= precedence(op))
        {
            apply_top(&mut values, pending.pop().expect("just checked"))?;
        }
        pending.push(op);
        values.push(
            remaining
                .next()
                .expect("a chain has one more operand than operators"),
        );
    }
    while let Some(op) = pending.pop() {
        apply_top(&mut values, op)?;
    }
    let combined = values.pop().expect("a chain always leaves one value");

    match ternary {
        None => Ok(combined),
        Some(t) => Ok(Expr::Ternary {
            cond: Box::new(combined),
            then_val: Box::new(lower_expr(&t.nodes.3, tree, module)?),
            else_val: Box::new(lower_expr(&t.nodes.5, tree, module)?),
        }),
    }
}

/// Pops the top two values and recombines them with `op`. Split out only
/// so `lower_binary_chain`'s two drain sites can't drift apart.
fn apply_top(values: &mut Vec<Expr>, op: &str) -> Result<(), String> {
    let rhs = values.pop().ok_or("malformed binary chain")?;
    let lhs = values.pop().ok_or("malformed binary chain")?;
    values.push(apply_binary_op(op, lhs, rhs)?);
    Ok(())
}

/// Lowers a string literal (`"lui"`) to the integer Verilog says it is:
/// its characters packed 8 bits each, first character in the most
/// significant byte, so `"lui"` is a 24-bit `0x6C7569`. There is no
/// string *type* involved -- IEEE 1800 §5.9 defines a string literal in an
/// expression as exactly this packed vector, which is why assigning one
/// to a `reg [63:0]` (picorv32's `new_ascii_instr`, a disassembly signal
/// for waveform viewing) simply zero-extends it.
///
/// Capped at 8 characters, because this kernel's values are `u64` and a
/// longer literal genuinely cannot be represented -- rejected with that
/// reason rather than truncated, since a silently truncated string is
/// both wrong and very hard to notice. Escape sequences are rejected for
/// the same reason: guessing at `\n` versus a literal backslash-n would
/// be a silent wrong value, and nothing needs them yet.
fn lower_string_literal(
    string: &sv_parser::StringLiteral,
    tree: &SyntaxTree,
) -> Result<Expr, String> {
    let raw = tree
        .get_str(&string.nodes.0)
        .ok_or("string literal unreadable")?;
    // `nodes.0` spans the quotes as written in the source.
    let body = raw.trim_start_matches('"').trim_end_matches('"');
    if body.contains('\\') {
        return Err(format!(
            "escape sequences in a string literal are not supported in v1: {raw}"
        ));
    }
    if !body.is_ascii() {
        return Err(format!(
            "a non-ASCII string literal is not supported in v1: {raw}"
        ));
    }
    if body.len() > 8 {
        return Err(format!(
            "string literal {raw} is {} characters, more than the 8 that fit in this kernel's \
             64-bit values",
            body.len()
        ));
    }

    let mut value = 0u64;
    for byte in body.bytes() {
        value = (value << 8) | u64::from(byte);
    }
    // An empty string is "equivalent to the value 0" (IEEE 1800 §5.9); a
    // zero-width literal would be meaningless to every consumer of
    // `expr_width`, so it takes the width of the one null character that
    // reading is closest to.
    let width = if body.is_empty() {
        8
    } else {
        body.len() as u32 * 8
    };
    Ok(Expr::Literal { value, width })
}

/// Combines two already-lowered operands with a binary operator.
///
/// A `$signed(...)` operand (`Expr::Signed`) is safe to pass straight
/// through to `+ & | ^ == != && ||` unmodified -- two's-complement
/// addition, bitwise operators, and equality are bit-identical whether
/// the operands are "meant" as signed or unsigned, as long as they're
/// already extended to a common width, which `Expr::Signed`'s own
/// evaluation (see `ictus_kernel::interpreter::eval_expr`) guarantees. `-` and `*`
/// (added alongside this guard) are safe the same way: two's-complement
/// subtraction and multiplication are *also* bit-identical regardless of
/// declared signedness, as long as only the low bits of a wrapping result
/// are kept -- which is exactly what `wrapping_sub`/`wrapping_mul` on a
/// full `u64` representation, truncated later by whatever narrower
/// context actually needs it, already does.
///
/// Ordering comparisons (`< <= > >=`) are different, and split three ways
/// by how many of their operands are `Signed`. With **both** signed, this
/// builds a real signed comparison out of the single `Expr::SignedLt`
/// variant -- `a > b` is `b < a`, `a <= b` is `!(b < a)`, `a >= b` is
/// `!(a < b)` -- correct as an `i64` comparison downstream precisely
/// because both operands arrive sign-extended across all 64 bits. With
/// **neither** signed, the ordinary unsigned comparison. With exactly
/// **one**, Verilog's own rule is to compare unsigned, but that needs the
/// signed operand truncated back to its own width first (an 8-bit -1 has
/// to read as 255, not as the 64-bit sign-extended pattern `Expr::Signed`
/// evaluates to) -- not implemented, and not needed by any real design
/// yet, so that combination is rejected rather than silently comparing
/// the sign-extended pattern as an enormous positive number.
///
/// The shift operators split three ways along the same axis. `<<`/`<<<`
/// are sign-agnostic (shifting left has no sign behavior to differ
/// about), so a `Signed` operand passes through like `+`/`-`/`*` do.
/// `>>` is a *logical* shift in Verilog even for a signed operand, which
/// a sign-extended `Expr::Signed` value can't represent (its extension
/// bits would shift down in place of the zeros Verilog wants), so that
/// combination is rejected like an ordering comparison. `>>>` is the one
/// that genuinely needs the distinction, and it's the one place a
/// `Signed` operand is actively *required* rather than tolerated: with
/// one, it lowers to `Expr::AShr` (correct precisely because the operand
/// arrives already sign-extended); without one, Verilog itself defines
/// `>>>` as an ordinary logical shift, so it lowers to `Expr::Shr`.
/// Division would still have the ordering-comparison problem if it were
/// ever added -- it isn't implemented at all, so it stays safely (if
/// incidentally) rejected by the `other` arm below.
fn apply_binary_op(op_text: &str, lhs: Expr, rhs: Expr) -> Result<Expr, String> {
    let is_ordering_comparison = matches!(op_text, "<" | "<=" | ">" | ">=");
    if is_ordering_comparison {
        let lhs_signed = width::is_signed(&lhs);
        let rhs_signed = width::is_signed(&rhs);
        match (lhs_signed, rhs_signed) {
            // Both signed: a real signed comparison, built from the one
            // `SignedLt` variant plus operand-swapping and negation.
            (true, true) => {
                return Ok(match op_text {
                    "<" => Expr::SignedLt(Box::new(lhs), Box::new(rhs)),
                    ">" => Expr::SignedLt(Box::new(rhs), Box::new(lhs)),
                    "<=" => Expr::Not(Box::new(Expr::SignedLt(Box::new(rhs), Box::new(lhs)))),
                    ">=" => Expr::Not(Box::new(Expr::SignedLt(Box::new(lhs), Box::new(rhs)))),
                    _ => unreachable!("is_ordering_comparison covers exactly these four"),
                });
            }
            // Exactly one signed: Verilog says compare *unsigned* here --
            // but doing that correctly needs the signed operand
            // re-truncated to its own width first (an 8-bit -1 has to read
            // as 255, not as the 64-bit sign-extended pattern
            // `Expr::Signed` evaluates to). Not implemented, and no real
            // design has needed it, so it's rejected rather than silently
            // comparing that huge pattern.
            (true, false) | (false, true) => {
                return Err(
                    "a mixed signed/unsigned comparison (only one operand is $signed(...)) is \
                     not supported in v1 -- Verilog compares these as *unsigned*, which needs \
                     the signed operand truncated back to its own width first"
                        .to_string(),
                );
            }
            // Neither signed: the ordinary unsigned comparison below.
            (false, false) => {}
        }
    }

    // Verilog's `>>` zero-fills for a signed operand just as it does for
    // an unsigned one (that difference is exactly what `>>>` exists for),
    // but `Expr::Signed` evaluates to a value already sign-extended across
    // all 64 bits -- so a logical shift of it would pull those extension
    // bits down into the result instead of zeros. Rejected rather than
    // silently producing that, the same way an ordering comparison of a
    // `Signed` operand is above; no real design has needed it yet.
    if op_text == ">>" && width::is_signed(&lhs) {
        return Err(
            "a logical right shift of a $signed(...) value (`$signed(x) >> n`) is not \
             supported in v1 -- use `>>>` for an arithmetic (sign-replicating) shift, which \
             is what a signed operand almost always means"
                .to_string(),
        );
    }

    match op_text {
        "+" => Ok(Expr::Add(Box::new(lhs), Box::new(rhs))),
        "-" => Ok(Expr::Sub(Box::new(lhs), Box::new(rhs))),
        "*" => Ok(Expr::Mul(Box::new(lhs), Box::new(rhs))),
        // `<<<` is bit-for-bit identical to `<<` in Verilog -- shifting
        // left has no sign behavior to differ about -- so both lower to
        // the same node rather than getting a distinct one.
        "<<" | "<<<" => Ok(Expr::Shl(Box::new(lhs), Box::new(rhs))),
        ">>" => Ok(Expr::Shr(Box::new(lhs), Box::new(rhs))),
        // `>>>` differs from `>>` *only* for a signed left operand; on an
        // unsigned one Verilog defines it as an ordinary logical shift, so
        // that's what it lowers to -- not an approximation, the LRM's own
        // rule. Signedness is the whole expression's, per IEEE 1800
        // §11.8.1 (`width::is_signed`), not just whether the operand is
        // literally a `$signed(...)`: `($signed(a) + $signed(b)) >>> n` is
        // a signed shift too. (This check, and the comparison one above,
        // used to look only at the operand itself and missed that case;
        // see decisions.md D31.)
        ">>>" => {
            if width::is_signed(&lhs) {
                Ok(Expr::AShr(Box::new(lhs), Box::new(rhs)))
            } else {
                Ok(Expr::Shr(Box::new(lhs), Box::new(rhs)))
            }
        }
        "&" => Ok(Expr::And(Box::new(lhs), Box::new(rhs))),
        "|" => Ok(Expr::Or(Box::new(lhs), Box::new(rhs))),
        "^" => Ok(Expr::Xor(Box::new(lhs), Box::new(rhs))),
        "==" => Ok(Expr::Eq(Box::new(lhs), Box::new(rhs))),
        "!=" => Ok(Expr::Ne(Box::new(lhs), Box::new(rhs))),
        "<" => Ok(Expr::Lt(Box::new(lhs), Box::new(rhs))),
        "<=" => Ok(Expr::Le(Box::new(lhs), Box::new(rhs))),
        ">" => Ok(Expr::Gt(Box::new(lhs), Box::new(rhs))),
        ">=" => Ok(Expr::Ge(Box::new(lhs), Box::new(rhs))),
        "&&" => Ok(Expr::LogicalAnd(Box::new(lhs), Box::new(rhs))),
        "||" => Ok(Expr::LogicalOr(Box::new(lhs), Box::new(rhs))),
        other => Err(format!("unsupported binary operator '{other}'")),
    }
}

/// Matches `Primary`'s own variants directly rather than deep-searching
/// its subtree for `Number`/`HierarchicalIdentifier` -- a deep search is
/// too permissive here: for a parenthesized sub-expression like
/// `(a == b)`, searching the whole subtree for the first
/// `HierarchicalIdentifier` finds `a` (nested inside the parenthesized
/// expression) and would wrongly lower the *entire* primary as just a
/// reference to `a`, silently discarding the `== b` part. Matching the
/// immediate variant avoids reaching past the primary's own top level.
fn lower_primary(
    primary: &sv_parser::Primary,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    use sv_parser::Primary as P;
    match primary {
        P::PrimaryLiteral(lit) => match &**lit {
            sv_parser::PrimaryLiteral::Number(number) => lower_number(number, tree),
            sv_parser::PrimaryLiteral::StringLiteral(string) => lower_string_literal(string, tree),
            other => Err(format!("literal form not supported in v1: {other:?}")),
        },
        P::Hierarchical(h) => {
            let simple = unwrap_node!(&h.nodes.1, SimpleIdentifier)
                .ok_or("identifier reference unreadable")?;
            let name = ident_str(simple, tree).ok_or("identifier reference unreadable")?;
            // A parameter isn't a signal -- it's a compile-time constant,
            // resolved to a plain Literal right here rather than an
            // Expr::Ref, since it has no SignalId and the kernel never
            // needs to know it existed (see lower_parameters).
            // A `for` loop variable is bound in `parameters` too, inside
            // the loop body -- see `lower_for`.
            let base = if let Some(id) = module.signal_id(name) {
                Expr::Ref(id)
            } else if let Some(&(value, width)) = module.parameters.get(name) {
                Expr::Literal { value, width }
            } else if module.integers.contains(name) {
                return Err(integer_outside_loop(name));
            } else {
                return Err(format!("reference to unknown signal or parameter '{name}'"));
            };
            lower_select(&h.nodes.2, base, tree, module)
        }
        P::MintypmaxExpression(paren) => match &paren.nodes.0.nodes.1 {
            sv_parser::MintypmaxExpression::Expression(inner) => lower_expr(inner, tree, module),
            sv_parser::MintypmaxExpression::Ternary(_) => {
                Err("min:typ:max expressions are not supported in v1".to_string())
            }
        },
        P::Concatenation(concat) => {
            if concat.nodes.1.is_some() {
                return Err(
                    "indexing into a concatenation (`{a,b}[3:0]`) is not supported in v1"
                        .to_string(),
                );
            }
            lower_concatenation(&concat.nodes.0, tree, module)
        }
        P::MultipleConcatenation(mc) => {
            if mc.nodes.1.is_some() {
                return Err(
                    "indexing into a replication concatenation (`{4{a}}[3:0]`) is not supported in v1"
                        .to_string(),
                );
            }
            lower_multiple_concatenation(&mc.nodes.0, tree, module)
        }
        P::FunctionSubroutineCall(call) => lower_system_function_call(call, tree, module),
        other => Err(format!(
            "primary expression form not supported in v1: {other:?}"
        )),
    }
}

/// Lowers a system function/task call -- v1 only supports `$signed(expr)`
/// (see `ictus_ir::Expr::Signed`'s doc comment for its semantics and why
/// v1 needs it: picorv32 uses it throughout for RISC-V immediate
/// sign-extension, e.g. `decoded_imm <= $signed(mem_rdata_q[31:20]);`).
/// `$unsigned(expr)` is supported too, as a select of all its bits. Every
/// other system function (`$display`, `$clog2`, ...) and every
/// other `SubroutineCall` form (a plain task/function call, a method
/// call, `randomize()`) is rejected, not guessed at.
fn lower_system_function_call(
    call: &sv_parser::FunctionSubroutineCall,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    let sv_parser::SubroutineCall::SystemTfCall(sys) = &call.nodes.0 else {
        return Err(
            "only the $signed system function is supported in v1 (no plain task/function \
             calls, method calls, or randomize())"
                .to_string(),
        );
    };
    let sv_parser::SystemTfCall::ArgExpression(args) = &**sys else {
        return Err(
            "this system function form is not supported in v1 (only $signed(expr), a single \
             plain-expression argument)"
                .to_string(),
        );
    };

    let name = tree
        .get_str(&args.nodes.0.nodes.0)
        .ok_or("system function name unreadable")?;
    if name != "$signed" && name != "$unsigned" {
        return Err(format!(
            "system function '{name}' is not supported in v1 (only $signed and $unsigned are)"
        ));
    }

    let arguments = args.nodes.1.nodes.1 .0.contents();
    if arguments.len() != 1 {
        return Err(format!("{name}(...) must take exactly one argument in v1"));
    }
    let argument = arguments[0]
        .as_ref()
        .ok_or_else(|| format!("{name}(...) argument is missing"))?;

    let inner = lower_expr(argument, tree, module)?;
    let width = expr_width(&inner, module)?;
    if name == "$unsigned" {
        // The same bits, read as unsigned, at the argument's own
        // (self-determined) width -- which is exactly a select of all of
        // them: a select is unsigned, and `width` sizes its base on its
        // own, so `$unsigned(a + b)` still drops the carry, and
        // `$unsigned($signed(x))` drops the sign extension.
        return Ok(Expr::Select {
            base: Box::new(inner),
            msb: width - 1,
            lsb: 0,
        });
    }
    Ok(Expr::Signed(Box::new(inner), width))
}

/// Applies a `Select` (`x[3]`, `x[i]`, `x[7:0]`, or neither for a plain
/// reference) to an already-lowered `base` expression. Part-select bounds
/// (`x[7:0]`) must still be constants known at lowering time, and so must
/// an indexed part-select's base (`x[j +: 4]`, see `lower_indexed_range`);
/// every constant select is checked against its base's width (see
/// `check_read_range`). A single bit-select's index (`x[3]` or `x[i]`) can be
/// anything: an expression that folds to a constant at lowering time
/// (via `try_const_fold` -- not just a bare literal like `3`, but
/// anything built from literals and already-resolved parameter
/// references, e.g. `regindex_bits-1`) lowers to `Expr::Select`, same as
/// before; anything that doesn't fold (a genuine signal reference
/// somewhere in the index) lowers to `Expr::DynamicBitSelect` and is
/// evaluated fresh at simulation time instead.
fn lower_select(
    select: &sv_parser::Select,
    base: Expr,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    // An index on an *array* signal selects an element, not a bit -- and
    // that's true whether or not the index is constant, unlike a
    // bit-select. Checked before the bit-select handling below, which
    // would otherwise read `mem[3]` as bit 3 of `mem`.
    if let Expr::Ref(id) = base {
        if module.signals[id].depth.is_some() {
            return lower_array_index(select, id, tree, module);
        }
    }

    // Indices are written against the base's declared range and become bit
    // positions here (see `DeclaredRange`): `r[1]` of `reg [8:1] r` is
    // position 0, as is `q[7]` of `reg [0:7] q`.
    let range = module.packed_range(&base)?;
    let what = "a select";

    // Part-select: `x[msb:lsb]`, or indexed, `x[base +: width]`.
    if let Some(bracket) = &select.nodes.2 {
        let (msb, lsb) = match &bracket.nodes.1 {
            sv_parser::PartSelectRange::ConstantRange(written) => {
                let first = lower_constant_index(&written.nodes.0, tree, module.parameters)?;
                let second = lower_constant_index(&written.nodes.2, tree, module.parameters)?;
                range.positions(first, second, true, what)?
            }
            sv_parser::PartSelectRange::IndexedRange(indexed) => {
                let (high, low) = lower_indexed_range(indexed, tree, module)?;
                range.positions(high, low, false, what)?
            }
        };
        return Ok(Expr::Select {
            base: Box::new(base),
            msb,
            lsb,
        });
    }

    // Bit-select: `x[3]` (or no select at all, if the bracket list is empty).
    match select.nodes.1.nodes.0.as_slice() {
        [] => Ok(base),
        [only] => {
            let index = lower_expr(&only.nodes.1, tree, module)?;
            match try_const_fold(&index) {
                Some(value) => {
                    let index = constant_bit(value)?;
                    let (bit, _) = range.positions(index, index, false, what)?;
                    Ok(Expr::Select {
                        base: Box::new(base),
                        msb: bit,
                        lsb: bit,
                    })
                }
                // Not foldable at lowering time (a genuine signal
                // reference somewhere in the index expression) -- evaluated
                // fresh each simulation cycle instead, at the position the
                // index names.
                None => Ok(Expr::DynamicBitSelect {
                    base: Box::new(base),
                    index: Box::new(range.position_expr(index)),
                }),
            }
        }
        _ => Err("multi-dimensional array indexing is not supported in v1".to_string()),
    }
}

/// Lowers an index applied to an *array* signal (`mem[i]`) into an
/// element read. Shared by the read side (`lower_select`) and the write
/// side (`lower_array_target`), which need the same index expression and
/// the same restrictions -- exactly one index (no multi-dimensional
/// array), and no bit range layered on top of the element, since
/// `Stmt::ArrayAssign` can't represent a partial element write and
/// letting it lower on the read side alone would be a confusing
/// asymmetry.
fn lower_array_index(
    select: &sv_parser::Select,
    array: SignalId,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    let name = &module.signals[array].name;
    if select.nodes.2.is_some() {
        return Err(format!(
            "a bit-select/part-select of an array element (`{name}[i][n:m]`) is not supported \
             in v1 -- read or write the whole element"
        ));
    }
    match select.nodes.1.nodes.0.as_slice() {
        [] => Err(format!(
            "array '{name}' is used without an index -- v1 has no whole-array read or write, \
             only `{name}[i]`"
        )),
        [only] => {
            // Elements are numbered as declared: `mem [1:4]` has `mem[1]`
            // through `mem[4]`, stored in slots 0 to 3. Which way the range
            // runs doesn't matter -- unlike a vector's bits, elements aren't
            // packed into one number, so any consistent slot order works --
            // only where it starts does. An index below that comes out
            // negative and wraps to a slot that doesn't exist, which reads
            // as 0 and drops a write, the same as any out-of-range index.
            let index = lower_expr(&only.nodes.1, tree, module)?;
            let low = module
                .ranges
                .get(&array)
                .and_then(|r| r.unpacked)
                .map_or(0, DeclaredRange::low);
            let index = if low == 0 {
                index
            } else {
                Expr::Sub(
                    Box::new(index),
                    Box::new(Expr::Literal {
                        value: u64::from(low),
                        width: 32,
                    }),
                )
            };
            Ok(Expr::ArrayRead {
                array,
                index: Box::new(index),
            })
        }
        // A second index on a one-dimensional array is a bit-select of the
        // chosen element (`mem[i][3]`) -- the parser can't tell that apart
        // from a genuinely multi-dimensional array, and neither is
        // supported, so the message covers both readings.
        _ => Err(format!(
            "indexing array element '{name}[i]' further (a bit-select of the element, or a \
             multi-dimensional array) is not supported in v1"
        )),
    }
}

/// Resolves an indexed part-select -- `x[base +: width]`, bits `base`
/// upward, or `x[base -: width]`, bits `base` downward -- to the `(msb,
/// lsb)` it selects, for reads and assignment targets alike. Verilog
/// requires the width to be constant but lets the base vary at run time;
/// v1 needs the base constant too, which is what a `for` loop variable is
/// once the loop is unrolled (picorv32's multiplier: `next_rd[j +:
/// CARRY_CHAIN]`).
fn lower_indexed_range(
    range: &sv_parser::IndexedRange,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<(u32, u32), String> {
    let base = lower_expr(&range.nodes.0, tree, module)?;
    let base = try_const_fold(&base).ok_or(
        "an indexed part-select (`x[base +: width]`) whose base isn't a compile-time constant \
         is not supported in v1 -- a constant base, such as a `for` loop variable, is",
    )?;
    let base = constant_bit(base)?;
    let width = lower_constant_index(&range.nodes.2, tree, module.parameters)?;
    if width == 0 {
        return Err("an indexed part-select's width must be at least 1".to_string());
    }
    let op = symbol_text(&range.nodes.1, tree).ok_or("indexed part-select operator unreadable")?;
    let range = match op {
        "+:" => base.checked_add(width - 1).map(|msb| (msb, base)),
        "-:" => base.checked_sub(width - 1).map(|lsb| (base, lsb)),
        other => return Err(format!("unknown indexed part-select operator '{other}'")),
    };
    range.ok_or_else(|| format!("indexed part-select `[{base} {op} {width}]` reaches below bit 0"))
}

/// A constant bit position, which must fit a `u32` -- a plain `as u32`
/// would wrap a huge value (a negative index computed on 64 bits, say)
/// into a small, valid-looking one.
fn constant_bit(value: u64) -> Result<u32, String> {
    u32::try_from(value).map_err(|_| format!("bit position {value} is out of range"))
}


/// A bit-select/part-select bound (`x[7:0]`) is the same constant-
/// expression grammar a `parameter`/`localparam` default or a
/// packed-range bound uses -- see `lower_constant_expr`, which this
/// reuses rather than keeping a separate, less capable evaluator.
fn lower_constant_index(
    expr: &sv_parser::ConstantExpression,
    tree: &SyntaxTree,
    parameters: &HashMap<String, (u64, u32)>,
) -> Result<u32, String> {
    let folded = lower_constant_expr(expr, tree, parameters)?;
    try_const_fold(&folded)
        .map(|value| value as u32)
        .ok_or_else(|| {
            "a bit-select/part-select bound or array dimension does not reduce to a \
             compile-time constant"
                .to_string()
        })
}

fn lower_concatenation(
    concat: &sv_parser::Concatenation,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    let exprs = concat.nodes.0.nodes.1.contents();
    if exprs.is_empty() {
        return Err("an empty concatenation `{}` is not supported in v1".to_string());
    }

    let mut parts = Vec::with_capacity(exprs.len());
    for e in exprs {
        let lowered = lower_expr(e, tree, module)?;
        let width = expr_width(&lowered, module)?;
        parts.push((lowered, width));
    }
    Ok(Expr::Concat(parts))
}

/// Lowers a replication/multiple concatenation (`{4{a}}`, `{2{a,b}}` --
/// Verilog's `{N{...}}` syntax, distinct from the plain `{a,b}`
/// concatenation `lower_concatenation` handles): the inner `{...}` is
/// lowered exactly like any other concatenation, and the count `N` --
/// which must reduce to a compile-time constant, same restriction as a
/// bit-select/part-select bound (see `lower_constant_index`) -- says how
/// many times to repeat its parts. No new IR is needed: since the count
/// is known at lowering time, the result is just a flat `Expr::Concat`
/// whose part list is the inner concatenation's own parts, physically
/// repeated (each repetition an independent clone -- there's nothing
/// shared to alias) `N` times in a row, exactly as if the source had
/// written that many literal copies of `{...}` back to back. A count of
/// `0` is legal Verilog (a deliberate zero-width contribution, typically
/// used inside a *larger* concatenation) but not supported in v1 --
/// `Expr::Concat` can't represent an empty part list any more than a
/// plain `{}` can (see `lower_concatenation`'s identical restriction).
fn lower_multiple_concatenation(
    mc: &sv_parser::MultipleConcatenation,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Expr, String> {
    let (count_expr, concat) = &mc.nodes.0.nodes.1;

    let count = match lower_expr(count_expr, tree, module)? {
        Expr::Literal { value, .. } => value,
        _ => {
            return Err(
                "a replication count (`{N{...}}`) must be a compile-time constant in v1"
                    .to_string(),
            )
        }
    };
    if count == 0 {
        return Err(
            "a replication count of 0 (`{0{...}}`) is not supported in v1 (Expr::Concat can't \
             represent an empty part list)"
                .to_string(),
        );
    }

    let Expr::Concat(parts) = lower_concatenation(concat, tree, module)? else {
        unreachable!("lower_concatenation always returns Expr::Concat");
    };

    let mut replicated = Vec::with_capacity(parts.len() * count as usize);
    for _ in 0..count {
        replicated.extend(parts.iter().cloned());
    }
    Ok(Expr::Concat(replicated))
}

/// The self-determined width of an already-lowered expression -- what
/// IEEE 1800 §11.6 gives it on its own. Two callers need it while an
/// expression is being built: packing concatenation operands into their
/// bit positions, and telling a unary operator how many bits it covers.
///
/// This is `width::self_type`'s width, so there is one set of width rules
/// in the frontend rather than two that can drift. That also closed the
/// gap this function used to have (decisions.md D24): a shift is its left
/// operand's width, which is now known, so a shift result can be a
/// concatenation part. An expression mixing `$signed(...)` with unsigned
/// operands is rejected here too; see `width`'s module comment.
pub fn expr_width(expr: &Expr, module: &Module) -> Result<u32, String> {
    width::self_type(expr, module).map(|ty| ty.width)
}

/// Extracts a `(msb, lsb)` write range from an assignment target that uses
/// a *constant* bit-select/part-select (`x[3:0] <= v;`, `x[5] <= v;`, or
/// `assign x[3:0] = v;`) -- `None` means the target is a plain reference
/// with no select at all, the overwhelmingly common case. `target` is
/// searched for a `Select` node the same way its identifier already is.
///
/// Only constant bounds are supported: a *variable* bit-select target
/// (`x[i] <= v;`, `i` a genuine signal -- checked via `try_const_fold`,
/// the same helper `lower_select`'s read-side bit-select uses, so
/// `x[regindex_bits-1] <= v;` is accepted the same way a read would be)
/// or an indexed part-select with a variable base would need the
/// kernel to compute the write range at simulation time rather than
/// lowering time, which the kernel doesn't implement -- both are
/// rejected here (an indexed part-select with a *constant* base, such as
/// an unrolled `for` loop variable, is fine: see `lower_indexed_range`) with a specific error rather than silently doing the
/// wrong thing. Multi-dimensional indexing (array signals) is likewise
/// rejected, matching `lower_select`'s read-side restriction.
fn lower_select_target_range<'a, T>(
    target: &'a T,
    target_name: &str,
    target_id: SignalId,
    tree: &SyntaxTree,
    module: &Ctx,
) -> Result<Option<(u32, u32)>, String>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    let Some(RefNode::Select(select)) = unwrap_node!(target, Select) else {
        return Ok(None);
    };
    // Indices are written against the target's declared range; the write
    // range is in bit positions. See `DeclaredRange`.
    let range = module.packed_range(&Expr::Ref(target_id))?;
    let what = format!("assignment target '{target_name}'");

    // Part-select: `x[msb:lsb]`.
    if let Some(bracket) = &select.nodes.2 {
        return match &bracket.nodes.1 {
            sv_parser::PartSelectRange::ConstantRange(written) => {
                let first = lower_constant_index(&written.nodes.0, tree, module.parameters)?;
                let second = lower_constant_index(&written.nodes.2, tree, module.parameters)?;
                Ok(Some(range.positions(first, second, true, &what)?))
            }
            sv_parser::PartSelectRange::IndexedRange(indexed) => {
                let (high, low) = lower_indexed_range(indexed, tree, module)?;
                Ok(Some(range.positions(high, low, false, &what)?))
            }
        };
    }

    // Bit-select: `x[3]` (or no select at all, if the bracket list is empty).
    match select.nodes.1.nodes.0.as_slice() {
        [] => Ok(None),
        [only] => {
            let index = lower_expr(&only.nodes.1, tree, module)?;
            match try_const_fold(&index) {
                Some(value) => {
                    let bit = constant_bit(value)?;
                    Ok(Some(range.positions(bit, bit, false, &what)?))
                }
                None => Err(format!(
                    "assignment target '{target_name}' uses a variable-indexed bit-select (`x[i] <= v;`), which v1 doesn't support as a write target"
                )),
            }
        }
        _ => Err(format!(
            "assignment target '{target_name}' uses multi-dimensional indexing, which v1 doesn't support"
        )),
    }
}


fn symbol_text<'a, T>(op: &'a T, tree: &'a SyntaxTree) -> Option<&'a str>
where
    &'a T: IntoIterator<Item = RefNode<'a>>,
{
    op.into_iter().find_map(|n| match n {
        RefNode::Locate(l) => tree.get_str(l),
        _ => None,
    })
}

/// Takes the concrete `Number` type for the same reason `lower_expr` takes
/// `&Expression` rather than `RefNode`: matching its variants directly is
/// precise, instead of pattern-matching a `RefNode` shape that's only
/// reliable when it comes straight from the tree walker.
fn lower_number(number: &Number, tree: &SyntaxTree) -> Result<Expr, String> {
    let integral = match number {
        Number::IntegralNumber(i) => i,
        Number::RealNumber(_) => return Err("real number literals are not supported".to_string()),
    };
    match &**integral {
        IntegralNumber::DecimalNumber(d) => lower_decimal_number(d, tree),
        IntegralNumber::BinaryNumber(b) => {
            let width = lower_size(&b.nodes.0, tree)?;
            let text = locate_text(&b.nodes.2.nodes.0, tree)?;
            let value = parse_binary_literal_value(&strip_underscores(text))?;
            Ok(Expr::Literal { value, width })
        }
        IntegralNumber::HexNumber(h) => {
            let width = lower_size(&h.nodes.0, tree)?;
            let text = locate_text(&h.nodes.2.nodes.0, tree)?;
            let value = parse_hex_literal_value(&strip_underscores(text))?;
            Ok(Expr::Literal { value, width })
        }
        IntegralNumber::OctalNumber(_) => Err("octal literals are not supported in v1".to_string()),
    }
}

/// A 4-state `x`/`z` digit *outside* a `case`/`casez`/`casex` item's own
/// wildcard matching (see `lower_wildcard_binary`, which this deliberately
/// doesn't share code with -- that one tracks a `care_mask` for pattern
/// matching, this one just needs a plain value) has no real meaning in
/// this 2-state kernel (decisions.md D6) -- resolved to the bit `0`,
/// matching Verilator's own default X-handling policy (a real precedent
/// for exactly this choice, not a guess). See decisions.md D19 for the
/// full reasoning and why this is a deliberate, narrow literal-parsing
/// policy, not the (much larger, still-future) real 4-state signal
/// tracking D6 describes.
fn parse_binary_literal_value(digits: &str) -> Result<u64, String> {
    let mut value: u64 = 0;
    for ch in digits.chars() {
        value <<= 1;
        match ch {
            '0' => {}
            '1' => value |= 1,
            'x' | 'X' | 'z' | 'Z' => {}
            other => {
                return Err(format!(
                    "unexpected character '{other}' in binary literal '{digits}'"
                ))
            }
        }
    }
    Ok(value)
}

/// Same policy as `parse_binary_literal_value` (see its doc comment), one
/// hex digit at a time -- an `x`/`z` hex digit stands for four unknown
/// bits at once, all resolved to `0`.
fn parse_hex_literal_value(digits: &str) -> Result<u64, String> {
    let mut value: u64 = 0;
    for ch in digits.chars() {
        value <<= 4;
        match ch {
            'x' | 'X' | 'z' | 'Z' => {}
            _ => {
                let digit = ch.to_digit(16).ok_or_else(|| {
                    format!("unexpected character '{ch}' in hex literal '{digits}'")
                })?;
                value |= u64::from(digit);
            }
        }
    }
    Ok(value)
}

fn lower_decimal_number(decimal: &DecimalNumber, tree: &SyntaxTree) -> Result<Expr, String> {
    match decimal {
        DecimalNumber::UnsignedNumber(u) => {
            let text = locate_text(&u.nodes.0, tree)?;
            let value = strip_underscores(text)
                .parse::<u64>()
                .map_err(|_| format!("could not parse decimal literal '{text}'"))?;
            Ok(Expr::Literal { value, width: 32 })
        }
        DecimalNumber::BaseUnsigned(b) => {
            let width = lower_size(&b.nodes.0, tree)?;
            let text = locate_text(&b.nodes.2.nodes.0, tree)?;
            let value = strip_underscores(text)
                .parse::<u64>()
                .map_err(|_| format!("could not parse decimal literal '{text}'"))?;
            Ok(Expr::Literal { value, width })
        }
        // A whole-value `x`/`z` decimal literal (`8'dx`/`8'dz` -- decimal
        // 4-state values are all-or-nothing, unlike binary/hex which can
        // mix `x`/`z` with real digits per-bit) -- same "resolves to 0"
        // policy as parse_binary_literal_value/parse_hex_literal_value,
        // just with no per-digit parsing needed since the whole value is
        // already known to be all-`x`/all-`z`.
        DecimalNumber::BaseXNumber(b) => {
            let width = lower_size(&b.nodes.0, tree)?;
            Ok(Expr::Literal { value: 0, width })
        }
        DecimalNumber::BaseZNumber(b) => {
            let width = lower_size(&b.nodes.0, tree)?;
            Ok(Expr::Literal { value: 0, width })
        }
    }
}

fn lower_size(size: &Option<sv_parser::Size>, tree: &SyntaxTree) -> Result<u32, String> {
    match size {
        Some(s) => {
            let text = locate_text(&s.nodes.0.nodes.0, tree)?;
            strip_underscores(text)
                .parse::<u32>()
                .map_err(|_| format!("could not parse literal size '{text}'"))
        }
        None => Ok(32),
    }
}

fn locate_text<'a>(locate: &'a Locate, tree: &'a SyntaxTree) -> Result<&'a str, String> {
    tree.get_str(locate)
        .ok_or_else(|| "could not read literal text".to_string())
}

fn strip_underscores(s: &str) -> String {
    s.chars().filter(|c| *c != '_').collect()
}
