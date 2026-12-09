//! Signals wider than 64 bits, split into 64-bit chunks after lowering.
//!
//! **The problem.** Both engines hold every value in one 64-bit word. A
//! wider signal -- J1's 288-bit stack, a 128-bit bus -- used to be lowered
//! as though it fit, and lost everything above bit 63 without a word.
//!
//! **What this does instead.** Each such signal becomes several ordinary
//! signals of at most 64 bits ("chunks", lowest bits first, named
//! `tail[63:0]`, `tail[127:64]`, ...), and every read and write of it is
//! rewritten in terms of them. Nothing downstream changes: the kernel and
//! both engines still see only values that fit a word, so they need no
//! second code path, and the engines can't disagree about wide values
//! because neither has any.
//!
//! The rewrite works on *pieces*: a wide value is a list of `(expression,
//! width)` slices, lowest first, each at most 64 bits. A signal is its
//! chunks; a concatenation is its parts' pieces end to end; a part-select
//! cuts pieces out of its base's; a zero-extension appends zero literals.
//! Where a whole chunk is needed -- to write one, or to compare or combine
//! one with another -- the pieces covering it are packed into one
//! concatenation. Bitwise operators and `?:` work chunk by chunk, `==`
//! and `!=` combine per-chunk comparisons, a reduction combines per-chunk
//! reductions, and a truth test asks whether any chunk is non-zero.
//!
//! **Not supported, with an error naming it:** arithmetic, shifts and
//! ordering comparisons whose operands are wider than 64 bits, and
//! arithmetic evaluated in a context wider than 64 bits (`wide = a + b`,
//! where the carry out of bit 63 would be needed); arrays whose elements
//! are wider than 64 bits; a wide `case` selector; and a *blocking*
//! assignment to a wide signal whose value reads that signal, where
//! writing one chunk before reading the next would change the answer.
//!
//! **The safety net.** Whether or not anything was split, the last step
//! checks every expression in the module: none may be wider than 64 bits,
//! and none may read a split signal. A form this pass doesn't know is an
//! error there rather than a silent truncation again.

use ictus_ir::{Assign, CaseValue, Expr, Module, Signal, SignalId, Stmt, WideSignal};
use std::collections::HashMap;

/// A slice of a wide value: an expression whose low `.1` bits are the
/// slice's bits (any bits above that are ignored).
type Piece = (Expr, u32);

/// Splits every signal wider than 64 bits and rewrites the module to use
/// the pieces. See the module comment.
pub(crate) fn split_wide_signals(module: &mut Module) -> Result<(), String> {
    let wide: Vec<SignalId> = (0..module.signals.len())
        .filter(|&id| module.signals[id].width > 64)
        .collect();

    let mut chunks = HashMap::new();
    for &id in &wide {
        let signal = module.signals[id].clone();
        if signal.depth.is_some() {
            return Err(format!(
                "array '{}' has elements {} bits wide; v1 supports array elements of at most \
                 64 bits",
                signal.name, signal.width
            ));
        }
        let mut ids = Vec::new();
        for lo in (0..signal.width).step_by(64) {
            let width = (signal.width - lo).min(64);
            ids.push(module.push_signal(Signal {
                name: format!("{}[{}:{}]", signal.name, lo + width - 1, lo),
                width,
                direction: signal.direction,
                depth: None,
            }));
        }
        // The declared signal stays, unread and unwritten; its chunks are
        // the ports now.
        module.signals[id].direction = None;
        module.wide_signals.push(WideSignal {
            name: signal.name,
            width: signal.width,
            id,
            chunks: ids.clone(),
        });
        chunks.insert(id, ids);
    }

    if !chunks.is_empty() {
        let mut clocked = std::mem::take(&mut module.clocked_processes);
        let mut comb = std::mem::take(&mut module.comb_processes);
        let mut initial = std::mem::take(&mut module.initial_processes);
        let assigns = std::mem::take(&mut module.assigns);
        let splitter = Splitter {
            module,
            chunks: &chunks,
        };
        for process in &mut clocked {
            process.body = splitter.stmts(std::mem::take(&mut process.body))?;
        }
        for process in &mut comb {
            process.body = splitter.stmts(std::mem::take(&mut process.body))?;
        }
        for process in &mut initial {
            process.body = splitter.stmts(std::mem::take(&mut process.body))?;
        }
        let mut new_assigns = Vec::with_capacity(assigns.len());
        for assign in assigns {
            new_assigns.extend(splitter.assign(assign)?);
        }
        module.clocked_processes = clocked;
        module.comb_processes = comb;
        module.initial_processes = initial;
        module.assigns = new_assigns;
    }

    check_no_wide_values(module)
}

/// The width an expression's value actually occupies -- its self-
/// determined width, except that a `~` the frontend widened to its context
/// (`BitwiseNot`'s own width) and anything built from it occupy that.
fn value_width(expr: &Expr, module: &Module) -> u32 {
    let w = |e: &Expr| value_width(e, module);
    match expr {
        Expr::Literal { width, .. } => *width,
        Expr::Ref(id) => module.signals[*id].width,
        Expr::ArrayRead { array, .. } => module.signals[*array].width,
        Expr::Select { msb, lsb, .. } => msb - lsb + 1,
        Expr::Concat(parts) => parts.iter().map(|(_, width)| width).sum(),
        Expr::BitwiseNot(_, width) | Expr::Signed(_, width) => *width,
        Expr::Add(a, b)
        | Expr::Sub(a, b)
        | Expr::Mul(a, b)
        | Expr::And(a, b)
        | Expr::Or(a, b)
        | Expr::Xor(a, b) => w(a).max(w(b)),
        Expr::Shl(a, _) | Expr::Shr(a, _) | Expr::AShr(a, _) => w(a),
        Expr::Ternary {
            then_val, else_val, ..
        } => w(then_val).max(w(else_val)),
        Expr::DynamicBitSelect { .. }
        | Expr::Not(_)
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
        | Expr::LogicalOr(..) => 1,
    }
}

struct Splitter<'a> {
    module: &'a Module,
    chunks: &'a HashMap<SignalId, Vec<SignalId>>,
}

fn boxed(expr: Expr) -> Box<Expr> {
    Box::new(expr)
}

fn zero(width: u32) -> Expr {
    Expr::Literal { value: 0, width }
}

/// Combines a non-empty list with `op`, left to right.
fn fold(items: Vec<Expr>, op: fn(Box<Expr>, Box<Expr>) -> Expr) -> Expr {
    let mut items = items.into_iter();
    let first = items.next().expect("a wide value has at least two chunks");
    items.fold(first, |acc, item| op(boxed(acc), boxed(item)))
}

impl Splitter<'_> {
    fn width(&self, expr: &Expr) -> u32 {
        value_width(expr, self.module)
    }

    fn is_wide_signal(&self, id: SignalId) -> bool {
        self.chunks.contains_key(&id)
    }

    // ---- statements ----------------------------------------------------

    fn stmts(&self, stmts: Vec<Stmt>) -> Result<Vec<Stmt>, String> {
        let mut out = Vec::with_capacity(stmts.len());
        for stmt in stmts {
            out.extend(self.stmt(stmt)?);
        }
        Ok(out)
    }

    fn stmt(&self, stmt: Stmt) -> Result<Vec<Stmt>, String> {
        Ok(match stmt {
            Stmt::NonBlockingAssign {
                target,
                target_range,
                value,
            } => self
                .write(target, target_range, value)?
                .into_iter()
                .map(|(target, target_range, value)| Stmt::NonBlockingAssign {
                    target,
                    target_range,
                    value,
                })
                .collect(),
            Stmt::BlockingAssign {
                target,
                target_range,
                value,
            } => {
                let writes = self.write(target, target_range, value)?;
                // One chunk written before the next is evaluated: if a
                // later chunk's value reads an earlier chunk's target, it
                // would see the new value instead of the old.
                for (i, (written, ..)) in writes.iter().enumerate() {
                    if writes[i + 1..].iter().any(|(_, _, v)| v.reads(*written)) {
                        return Err(format!(
                            "a blocking assignment to '{}' (wider than 64 bits) reads the \
                             signal it writes, which v1 doesn't support -- it writes 64 bits \
                             at a time, so a later part would read an earlier part's new value. \
                             Use a non-blocking assignment, or a temporary",
                            self.module.signals[target].name
                        ));
                    }
                }
                writes
                    .into_iter()
                    .map(|(target, target_range, value)| Stmt::BlockingAssign {
                        target,
                        target_range,
                        value,
                    })
                    .collect()
            }
            Stmt::ArrayAssign {
                array,
                index,
                value,
            } => vec![Stmt::ArrayAssign {
                array,
                index: self.scalar(index)?,
                value: self.value(value, self.module.signals[array].width)?,
            }],
            Stmt::BlockingArrayAssign {
                array,
                index,
                value,
            } => vec![Stmt::BlockingArrayAssign {
                array,
                index: self.scalar(index)?,
                value: self.value(value, self.module.signals[array].width)?,
            }],
            Stmt::If {
                cond,
                then_branch,
                else_branch,
            } => vec![Stmt::If {
                cond: self.truth(cond)?,
                then_branch: self.stmts(then_branch)?,
                else_branch: self.stmts(else_branch)?,
            }],
            Stmt::Case {
                selector,
                arms,
                default,
            } => {
                if self.width(&selector) > 64 {
                    return Err(
                        "a `case` selector wider than 64 bits is not supported in v1".to_string(),
                    );
                }
                let mut new_arms = Vec::with_capacity(arms.len());
                for mut arm in arms {
                    for value in &mut arm.values {
                        if let CaseValue::Exact(expr) = value {
                            *expr = self.scalar(std::mem::replace(expr, zero(1)))?;
                        }
                    }
                    arm.body = self.stmts(arm.body)?;
                    new_arms.push(arm);
                }
                vec![Stmt::Case {
                    selector: self.narrow(selector)?,
                    arms: new_arms,
                    default: self.stmts(default)?,
                }]
            }
        })
    }

    fn assign(&self, assign: Assign) -> Result<Vec<Assign>, String> {
        Ok(self
            .write(assign.target, None, assign.value)?
            .into_iter()
            .map(|(target, range, value)| {
                debug_assert!(range.is_none(), "a continuous assign writes whole chunks");
                Assign { target, value }
            })
            .collect())
    }

    /// One write, as the chunk writes it becomes (just itself, rewritten,
    /// for a target of 64 bits or fewer).
    #[allow(clippy::type_complexity)]
    fn write(
        &self,
        target: SignalId,
        range: Option<(u32, u32)>,
        value: Expr,
    ) -> Result<Vec<(SignalId, Option<(u32, u32)>, Expr)>, String> {
        let Some(chunks) = self.chunks.get(&target) else {
            let width = match range {
                Some((msb, lsb)) => msb - lsb + 1,
                None => self.module.signals[target].width,
            };
            return Ok(vec![(target, range, self.value(value, width)?)]);
        };
        let (msb, lsb) = range.unwrap_or((self.module.signals[target].width - 1, 0));
        let pieces = self.pieces(value, msb - lsb + 1)?;
        let mut writes = Vec::new();
        for (k, &chunk) in chunks.iter().enumerate() {
            let chunk_lo = 64 * k as u32;
            let chunk_hi = chunk_lo + self.module.signals[chunk].width - 1;
            let (hi, lo) = (msb.min(chunk_hi), lsb.max(chunk_lo));
            if hi < lo {
                continue;
            }
            let value = pack_one(extract(&pieces, hi - lsb, lo - lsb));
            let whole = hi == chunk_hi && lo == chunk_lo;
            let range = (!whole).then_some((hi - chunk_lo, lo - chunk_lo));
            writes.push((chunk, range, value));
        }
        Ok(writes)
    }

    // ---- expressions of at most 64 bits ---------------------------------

    /// A value written to `width` (at most 64) bits: cut down from a wider
    /// value if it is one.
    fn value(&self, expr: Expr, width: u32) -> Result<Expr, String> {
        if self.width(&expr) > 64 {
            Ok(pack_one(self.pieces(expr, width.min(64))?))
        } else {
            self.narrow(expr)
        }
    }

    /// An index or shift amount: read whole, so it must fit.
    fn scalar(&self, expr: Expr) -> Result<Expr, String> {
        if self.width(&expr) > 64 {
            return Err(
                "an index, shift amount or `case` item wider than 64 bits is not supported in v1"
                    .to_string(),
            );
        }
        self.narrow(expr)
    }

    /// A truth value: non-zero anywhere.
    fn truth(&self, expr: Expr) -> Result<Expr, String> {
        let width = self.width(&expr);
        if width > 64 {
            Ok(fold(self.chunks_of(expr, width)?, Expr::LogicalOr))
        } else {
            self.narrow(expr)
        }
    }

    /// The 64-bit chunks of a value `width` bits wide, lowest first.
    fn chunks_of(&self, expr: Expr, width: u32) -> Result<Vec<Expr>, String> {
        Ok(pack(self.pieces(expr, width)?))
    }

    /// Rewrites an expression whose own value fits 64 bits, splitting any
    /// wider operand inside it.
    fn narrow(&self, expr: Expr) -> Result<Expr, String> {
        let n = |e: Box<Expr>| self.narrow(*e).map(boxed);
        let wide = |e: &Expr| self.width(e) > 64;
        Ok(match expr {
            Expr::Literal { .. } => expr,
            Expr::Ref(id) => {
                debug_assert!(!self.is_wide_signal(id), "a wide signal read as narrow");
                expr
            }
            Expr::ArrayRead { array, index } => Expr::ArrayRead {
                array,
                index: boxed(self.scalar(*index)?),
            },
            Expr::Select { base, msb, lsb } if wide(&base) => {
                let width = self.width(&base);
                pack_one(extract(&self.pieces(*base, width)?, msb, lsb))
            }
            Expr::Select { base, msb, lsb } => Expr::Select {
                base: n(base)?,
                msb,
                lsb,
            },
            Expr::DynamicBitSelect { base, index } if wide(&base) => {
                // Each chunk answers for its own 64 bits: `index - 64k`
                // wraps to a huge number below the chunk and runs past
                // 63 above it, and an out-of-range bit-select reads 0.
                let index = self.scalar(*index)?;
                let width = self.width(&base);
                let selects = self
                    .chunks_of(*base, width)?
                    .into_iter()
                    .enumerate()
                    .map(|(k, chunk)| {
                        let index = match k {
                            0 => index.clone(),
                            _ => Expr::Sub(
                                boxed(index.clone()),
                                boxed(Expr::Literal {
                                    value: 64 * k as u64,
                                    width: 64,
                                }),
                            ),
                        };
                        Expr::DynamicBitSelect {
                            base: boxed(chunk),
                            index: boxed(index),
                        }
                    })
                    .collect();
                fold(selects, Expr::Or)
            }
            Expr::DynamicBitSelect { base, index } => Expr::DynamicBitSelect {
                base: n(base)?,
                index: boxed(self.scalar(*index)?),
            },
            Expr::Concat(parts) => Expr::Concat(
                parts
                    .into_iter()
                    .map(|(part, width)| Ok((self.narrow(part)?, width)))
                    .collect::<Result<_, String>>()?,
            ),
            Expr::Not(a) => Expr::Not(boxed(self.truth(*a)?)),
            Expr::LogicalAnd(a, b) => {
                Expr::LogicalAnd(boxed(self.truth(*a)?), boxed(self.truth(*b)?))
            }
            Expr::LogicalOr(a, b) => {
                Expr::LogicalOr(boxed(self.truth(*a)?), boxed(self.truth(*b)?))
            }
            Expr::ReduceAnd(a, width) if width > 64 || wide(&a) => {
                self.reduce(*a, width, Expr::ReduceAnd, Expr::And)?
            }
            Expr::ReduceOr(a, width) if width > 64 || wide(&a) => {
                self.reduce(*a, width, Expr::ReduceOr, Expr::Or)?
            }
            Expr::ReduceXor(a, width) if width > 64 || wide(&a) => {
                self.reduce(*a, width, Expr::ReduceXor, Expr::Xor)?
            }
            Expr::ReduceAnd(a, width) => Expr::ReduceAnd(n(a)?, width),
            Expr::ReduceOr(a, width) => Expr::ReduceOr(n(a)?, width),
            Expr::ReduceXor(a, width) => Expr::ReduceXor(n(a)?, width),
            Expr::Eq(a, b) if wide(&a) || wide(&b) => {
                self.equality(*a, *b, Expr::Eq, Expr::LogicalAnd)?
            }
            Expr::Ne(a, b) if wide(&a) || wide(&b) => {
                self.equality(*a, *b, Expr::Ne, Expr::LogicalOr)?
            }
            Expr::Eq(a, b) => Expr::Eq(n(a)?, n(b)?),
            Expr::Ne(a, b) => Expr::Ne(n(a)?, n(b)?),
            Expr::Lt(a, b)
            | Expr::Le(a, b)
            | Expr::Gt(a, b)
            | Expr::Ge(a, b)
            | Expr::SignedLt(a, b)
            | Expr::Add(a, b)
            | Expr::Sub(a, b)
            | Expr::Mul(a, b)
            | Expr::Shl(a, b)
            | Expr::Shr(a, b)
            | Expr::AShr(a, b)
                if wide(&a) || wide(&b) =>
            {
                return Err(unsupported());
            }
            Expr::Lt(a, b) => Expr::Lt(n(a)?, n(b)?),
            Expr::Le(a, b) => Expr::Le(n(a)?, n(b)?),
            Expr::Gt(a, b) => Expr::Gt(n(a)?, n(b)?),
            Expr::Ge(a, b) => Expr::Ge(n(a)?, n(b)?),
            Expr::SignedLt(a, b) => Expr::SignedLt(n(a)?, n(b)?),
            Expr::Add(a, b) => Expr::Add(n(a)?, n(b)?),
            Expr::Sub(a, b) => Expr::Sub(n(a)?, n(b)?),
            Expr::Mul(a, b) => Expr::Mul(n(a)?, n(b)?),
            Expr::Shl(a, b) => Expr::Shl(n(a)?, boxed(self.scalar(*b)?)),
            Expr::Shr(a, b) => Expr::Shr(n(a)?, boxed(self.scalar(*b)?)),
            Expr::AShr(a, b) => Expr::AShr(n(a)?, boxed(self.scalar(*b)?)),
            // Narrow themselves, so their operands are too.
            Expr::And(a, b) => Expr::And(n(a)?, n(b)?),
            Expr::Or(a, b) => Expr::Or(n(a)?, n(b)?),
            Expr::Xor(a, b) => Expr::Xor(n(a)?, n(b)?),
            Expr::Ternary {
                cond,
                then_val,
                else_val,
            } => Expr::Ternary {
                cond: boxed(self.truth(*cond)?),
                then_val: n(then_val)?,
                else_val: n(else_val)?,
            },
            Expr::BitwiseNot(a, width) => Expr::BitwiseNot(n(a)?, width),
            Expr::Signed(a, _) if wide(&a) => return Err(unsupported()),
            Expr::Signed(a, width) => Expr::Signed(n(a)?, width),
        })
    }

    fn reduce(
        &self,
        operand: Expr,
        width: u32,
        per_chunk: fn(Box<Expr>, u32) -> Expr,
        combine: fn(Box<Expr>, Box<Expr>) -> Expr,
    ) -> Result<Expr, String> {
        let pieces = self.pieces(operand, width)?;
        let chunk_widths = chunk_widths(width);
        let reductions = pack(pieces)
            .into_iter()
            .zip(chunk_widths)
            .map(|(chunk, w)| per_chunk(boxed(chunk), w))
            .collect();
        Ok(fold(reductions, combine))
    }

    fn equality(
        &self,
        a: Expr,
        b: Expr,
        per_chunk: fn(Box<Expr>, Box<Expr>) -> Expr,
        combine: fn(Box<Expr>, Box<Expr>) -> Expr,
    ) -> Result<Expr, String> {
        let width = self.width(&a).max(self.width(&b));
        let a = self.chunks_of(a, width)?;
        let b = self.chunks_of(b, width)?;
        let compared = a
            .into_iter()
            .zip(b)
            .map(|(a, b)| per_chunk(boxed(a), boxed(b)))
            .collect();
        Ok(fold(compared, combine))
    }

    // ---- wide values, as pieces -----------------------------------------

    /// `expr`'s value at exactly `width` bits -- zero-extended or cut down
    /// as needed -- as pieces, lowest first.
    fn pieces(&self, expr: Expr, width: u32) -> Result<Vec<Piece>, String> {
        let own = self.width(&expr);
        let pieces = if own <= 64 {
            if width > 64 {
                // Zero-extension is the right answer only for an
                // expression whose value never needs bits above 63 in this
                // wider context. Arithmetic would: a carry, a borrow's
                // ones, a left shift's spill.
                reject_arithmetic_in_wide_context(&expr)?;
            }
            vec![(self.narrow(expr)?, own)]
        } else {
            match expr {
                Expr::Ref(id) => {
                    let chunks = self
                        .chunks
                        .get(&id)
                        .expect("every signal wider than 64 bits was split");
                    chunks
                        .iter()
                        .map(|&chunk| (Expr::Ref(chunk), self.module.signals[chunk].width))
                        .collect()
                }
                // A literal's value is one word; anything above it is 0.
                Expr::Literal { value, .. } => vec![(Expr::Literal { value, width: 64 }, 64)],
                Expr::Concat(parts) => {
                    let mut pieces = Vec::new();
                    for (part, part_width) in parts.into_iter().rev() {
                        pieces.extend(self.pieces(part, part_width)?);
                    }
                    pieces
                }
                Expr::Select { base, msb, lsb } => {
                    let base_width = self.width(&base);
                    extract(&self.pieces(*base, base_width)?, msb, lsb)
                }
                Expr::Ternary {
                    cond,
                    then_val,
                    else_val,
                } => {
                    let cond = self.truth(*cond)?;
                    let then_val = self.chunks_of(*then_val, own)?;
                    let else_val = self.chunks_of(*else_val, own)?;
                    then_val
                        .into_iter()
                        .zip(else_val)
                        .zip(chunk_widths(own))
                        .map(|((t, e), w)| {
                            let chunk = Expr::Ternary {
                                cond: boxed(cond.clone()),
                                then_val: boxed(t),
                                else_val: boxed(e),
                            };
                            (chunk, w)
                        })
                        .collect()
                }
                Expr::And(a, b) => self.bitwise(*a, *b, own, Expr::And)?,
                Expr::Or(a, b) => self.bitwise(*a, *b, own, Expr::Or)?,
                Expr::Xor(a, b) => self.bitwise(*a, *b, own, Expr::Xor)?,
                Expr::BitwiseNot(a, not_width) => self
                    .chunks_of(*a, not_width)?
                    .into_iter()
                    .zip(chunk_widths(not_width))
                    .map(|(chunk, w)| (Expr::BitwiseNot(boxed(chunk), w), w))
                    .collect(),
                _ => return Err(unsupported()),
            }
        };
        Ok(resize(pieces, width))
    }

    fn bitwise(
        &self,
        a: Expr,
        b: Expr,
        width: u32,
        op: fn(Box<Expr>, Box<Expr>) -> Expr,
    ) -> Result<Vec<Piece>, String> {
        let a = self.chunks_of(a, width)?;
        let b = self.chunks_of(b, width)?;
        Ok(a.into_iter()
            .zip(b)
            .zip(chunk_widths(width))
            .map(|((a, b), w)| (op(boxed(a), boxed(b)), w))
            .collect())
    }
}

fn unsupported() -> String {
    "arithmetic, a shift, an ordering comparison or `$signed` on a value wider than 64 bits \
     is not supported in v1 -- only selects, concatenation, `?:`, bitwise operators, \
     reductions, `==` and `!=` are"
        .to_string()
}

/// See `Splitter::pieces`. Follows only the operands evaluated in the
/// surrounding (wide) context; a self-determined operand -- a select's
/// base, a concatenation part, a comparison's sides -- is cut to its own
/// width before it is used, so whatever it computes can't leak upward.
fn reject_arithmetic_in_wide_context(expr: &Expr) -> Result<(), String> {
    match expr {
        Expr::Add(..)
        | Expr::Sub(..)
        | Expr::Mul(..)
        | Expr::Shl(..)
        | Expr::AShr(..)
        | Expr::Signed(..) => Err(
            "arithmetic, a left shift or `$signed` evaluated into a value wider than 64 bits \
             (for example `wide = a + b;`) is not supported in v1: the result could need bits \
             above 63"
                .to_string(),
        ),
        Expr::And(a, b) | Expr::Or(a, b) | Expr::Xor(a, b) => {
            reject_arithmetic_in_wide_context(a)?;
            reject_arithmetic_in_wide_context(b)
        }
        Expr::Ternary {
            then_val, else_val, ..
        } => {
            reject_arithmetic_in_wide_context(then_val)?;
            reject_arithmetic_in_wide_context(else_val)
        }
        Expr::Shr(a, _) => reject_arithmetic_in_wide_context(a),
        _ => Ok(()),
    }
}

/// The widths of the chunks a `width`-bit value splits into.
fn chunk_widths(width: u32) -> Vec<u32> {
    (0..width)
        .step_by(64)
        .map(|lo| (width - lo).min(64))
        .collect()
}

/// Bits `[msb:lsb]` of a value given as pieces, as pieces. Bits past the
/// value's end read as 0.
fn extract(pieces: &[Piece], msb: u32, lsb: u32) -> Vec<Piece> {
    let mut out = Vec::new();
    let mut offset = 0u32;
    for (expr, width) in pieces {
        let (lo, hi) = (offset, offset + width - 1);
        offset += width;
        let (from, to) = (lsb.max(lo), msb.min(hi));
        if from > to {
            continue;
        }
        if from == lo && to == hi {
            out.push((expr.clone(), *width));
        } else {
            let select = Expr::Select {
                base: boxed(expr.clone()),
                msb: to - lo,
                lsb: from - lo,
            };
            out.push((select, to - from + 1));
        }
    }
    // Never more than asked for, so this only ever zero-fills.
    resize(out, msb - lsb + 1)
}

/// Exactly `width` bits: the pieces cut down, or zero-filled above.
fn resize(pieces: Vec<Piece>, width: u32) -> Vec<Piece> {
    let have: u32 = pieces.iter().map(|(_, w)| w).sum();
    if have > width {
        return extract(&pieces, width - 1, 0);
    }
    let mut pieces = pieces;
    let mut missing = width - have;
    while missing > 0 {
        let w = missing.min(64);
        pieces.push((zero(w), w));
        missing -= w;
    }
    pieces
}

/// Packs pieces into 64-bit chunks, lowest first: each chunk a single
/// expression whose value is exactly the chunk's bits.
fn pack(pieces: Vec<Piece>) -> Vec<Expr> {
    let total: u32 = pieces.iter().map(|(_, w)| w).sum();
    chunk_widths(total)
        .into_iter()
        .enumerate()
        .map(|(k, w)| {
            let lo = 64 * k as u32;
            pack_one(extract(&pieces, lo + w - 1, lo))
        })
        .collect()
}

/// Packs pieces totalling at most 64 bits into one expression whose value
/// is exactly those bits.
fn pack_one(mut pieces: Vec<Piece>) -> Expr {
    debug_assert!(pieces.iter().map(|(_, w)| w).sum::<u32>() <= 64);
    if pieces.len() == 1 {
        let (expr, width) = pieces.pop().expect("one piece");
        return exact(expr, width);
    }
    // A concatenation masks each part to its width, and lists the highest
    // part first.
    pieces.reverse();
    Expr::Concat(pieces)
}

/// `expr` cut to its low `width` bits, unless it already has no others.
fn exact(expr: Expr, width: u32) -> Expr {
    let clean = match &expr {
        Expr::Literal { value, .. } => width >= 64 || value >> width == 0,
        Expr::Select { msb, lsb, .. } => msb - lsb < width,
        Expr::Concat(parts) => parts.iter().map(|(_, w)| w).sum::<u32>() <= width,
        _ => false,
    };
    if clean || width >= 64 {
        expr
    } else {
        Expr::Select {
            base: boxed(expr),
            msb: width - 1,
            lsb: 0,
        }
    }
}

/// The safety net: no expression anywhere wider than 64 bits, no read or
/// write of a split signal, and no select reaching past bit 63.
fn check_no_wide_values(module: &Module) -> Result<(), String> {
    let split: Vec<SignalId> = module.wide_signals.iter().map(|w| w.id).collect();
    let check_expr = |expr: &Expr| -> Result<(), String> {
        let mut problem = None;
        expr.visit(&mut |e| {
            if problem.is_some() {
                return;
            }
            let width = value_width(e, module);
            if width > 64 {
                problem = Some(format!("an expression {width} bits wide"));
            } else if let Expr::Select { msb, .. } = e {
                if *msb >= 64 {
                    problem = Some(format!("a select of bit {msb}"));
                }
            } else if let Expr::Ref(id) | Expr::ArrayRead { array: id, .. } = e {
                if split.contains(id) {
                    problem = Some(format!("a read of '{}'", module.signals[*id].name));
                }
            }
        });
        match problem {
            None => Ok(()),
            Some(what) => Err(format!(
                "internal error: {what} survived splitting values wider than 64 bits, and \
                 would be silently truncated -- please report this design"
            )),
        }
    };
    let check_target = |id: SignalId| -> Result<(), String> {
        if split.contains(&id) {
            return Err(format!(
                "internal error: a write to '{}' survived splitting values wider than 64 bits",
                module.signals[id].name
            ));
        }
        Ok(())
    };
    let check_stmts = |stmts: &[Stmt]| -> Result<(), String> {
        let mut result = Ok(());
        for stmt in stmts {
            stmt.visit_exprs(&mut |e| {
                if result.is_ok() {
                    result = check_expr(e);
                }
            });
            result.clone()?;
            check_targets(stmt, &check_target)?;
        }
        Ok(())
    };
    for process in &module.clocked_processes {
        check_stmts(&process.body)?;
    }
    for process in &module.comb_processes {
        check_stmts(&process.body)?;
    }
    for process in &module.initial_processes {
        check_stmts(&process.body)?;
    }
    for assign in &module.assigns {
        check_target(assign.target)?;
        check_expr(&assign.value)?;
    }
    Ok(())
}

fn check_targets(
    stmt: &Stmt,
    check: &impl Fn(SignalId) -> Result<(), String>,
) -> Result<(), String> {
    match stmt {
        Stmt::NonBlockingAssign { target, .. } | Stmt::BlockingAssign { target, .. } => {
            check(*target)
        }
        Stmt::ArrayAssign { array, .. } | Stmt::BlockingArrayAssign { array, .. } => check(*array),
        Stmt::If {
            then_branch,
            else_branch,
            ..
        } => {
            for s in then_branch.iter().chain(else_branch) {
                check_targets(s, check)?;
            }
            Ok(())
        }
        Stmt::Case { arms, default, .. } => {
            for s in arms.iter().flat_map(|a| &a.body).chain(default) {
                check_targets(s, check)?;
            }
            Ok(())
        }
    }
}
