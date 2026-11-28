//! Finds the string array, its decoders, and the rotation IIFE, proves which
//! decoder calls and element reads see a known string, and plans the rewrite.

use oxc_ast::ast::{
    ArrayExpressionElement, ArrowFunctionExpression, Expression, ExpressionStatement, FormalParameters, Function,
    FunctionBody, Program, Statement, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_syntax::reference::ReferenceId;
use oxc_syntax::scope::{ScopeFlags, ScopeId};
use oxc_syntax::symbol::SymbolId;
use rustc_hash::{FxHashMap, FxHashSet};

use super::decoding::Helpers;
use super::shape::{
    Decoder, DecoderCandidate, StringArray, decoder_candidate, match_array_variable, match_decoder, match_rotation,
    match_wrapper, reference_symbol,
};
use crate::ast_deobfuscate::annex_b::annex_b_shadowed_symbols;
use crate::ast_deobfuscate::webpack::shapes::simple_params;

mod walker;

use walker::Walker;

/// Upper bound on the string arrays analysed per body; each costs one walk.
const MAX_ARRAYS: usize = 8;
/// Walks of the whole source allowed per program.
const WALKS_PER_SOURCE_BYTE: usize = 16;
/// Upper bound on the decoders of one string array.
const MAX_DECODERS: usize = 8;
/// Checksum operations evaluated per program while solving rotations.
const MAX_ROTATION_WORK: usize = 50_000_000;
/// Inlined bytes allowed per source byte, so that inlining one long string
/// at many call sites cannot exhaust memory.
const INLINE_BYTES_PER_SOURCE_BYTE: usize = 4;
/// Inlined bytes always allowed, however short the source.
const MIN_INLINE_BYTES: usize = 1 << 20;

#[derive(Default)]
pub(super) struct Plan {
    /// The string each replaced expression reads: a decoder call, by its
    /// callee's reference, or an element read `a[N]`, by the reference to `a`.
    pub(super) replacements: FxHashMap<ReferenceId, String>,
    /// Addresses of the rotation IIFE statements to remove.
    pub(super) rotations: Vec<usize>,
    /// Decoder aliases whose every reference is replaced.
    pub(super) dead_aliases: FxHashSet<SymbolId>,
}

/// Work shared by every string array of a program.
struct Budget {
    /// Source bytes still allowed to be walked, one walk per array.
    walk_bytes: usize,
    /// Bytes still allowed to be inlined.
    inline_bytes: usize,
    /// Checksum operations still allowed while solving rotations.
    rotation_work: usize,
}

pub(super) fn address<T>(node: &T) -> usize {
    std::ptr::from_ref(node).addr()
}

pub(super) fn analyze(program: &Program<'_>, scoping: &Scoping) -> Plan {
    let mut plan = Plan::default();
    if scoping.root_scope_flags().contains_direct_eval() {
        return plan;
    }
    // In a classic script the decoder is a global, which indirect eval or
    // `Function` code can overwrite by name.
    let unresolved = scoping.root_unresolved_references();
    if program.source_type.is_script() && (unresolved.contains_key("eval") || unresolved.contains_key("Function")) {
        return plan;
    }
    let source_len = program.source_text.len();
    let mut analysis = Analysis {
        program,
        scoping,
        shadowed: annex_b_shadowed_symbols(program, scoping),
        budget: Budget {
            inline_bytes: source_len
                .saturating_mul(INLINE_BYTES_PER_SOURCE_BYTE)
                .max(MIN_INLINE_BYTES),
            rotation_work: MAX_ROTATION_WORK,
            walk_bytes: source_len.saturating_mul(WALKS_PER_SOURCE_BYTE),
        },
        plan: &mut plan,
    };
    analysis.analyze_body(&Body {
        statements: &program.body,
        scope: scoping.root_scope_id(),
        function: None,
    });
    analysis.visit_program(program);
    plan
}

/// A statement list whose leading declarations a string array may use: the
/// program, or a function body.
struct Body<'p, 'a> {
    statements: &'p [Statement<'a>],
    /// The scope its `var`s and function declarations belong to.
    scope: ScopeId,
    /// The function body; `None` for the program.
    function: Option<&'p FunctionBody<'a>>,
}

/// Analyses the program body and every function body.
struct Analysis<'s, 'p, 'a> {
    program: &'p Program<'a>,
    scoping: &'s Scoping,
    shadowed: FxHashSet<SymbolId>,
    budget: Budget,
    plan: &'s mut Plan,
}

impl<'a> Analysis<'_, '_, 'a> {
    /// Analyses the body of a function. Parameter expressions run before the
    /// body and cannot see its declarations, and inside a `with` body a
    /// global name such as `atob` may read the object's property, so such a
    /// function is left alone.
    fn analyze_function(&mut self, params: &FormalParameters<'a>, body: &FunctionBody<'a>, scope: Option<ScopeId>) {
        let scoping = self.scoping;
        if let Some(scope) = scope
            && simple_params(params).is_some()
            && !scoping
                .scope_ancestors(scope)
                .any(|ancestor| scoping.scope_flags(ancestor).is_with())
        {
            self.analyze_body(&Body {
                statements: &body.statements,
                scope,
                function: Some(body),
            });
        }
    }

    fn analyze_body(&mut self, body: &Body<'_, 'a>) {
        let mut arrays = body
            .statements
            .iter()
            .enumerate()
            .filter_map(|(index, stmt)| match stmt {
                Statement::FunctionDeclaration(func) => match_wrapper(func, self.scoping),
                Statement::VariableDeclaration(decl) => match_array_variable(decl, index),
                _ => None,
            })
            .take(MAX_ARRAYS)
            .peekable();
        if arrays.peek().is_none() {
            return;
        }
        let candidates: Vec<DecoderCandidate<'_, '_>> = body
            .statements
            .iter()
            .enumerate()
            .filter_map(|(index, stmt)| decoder_candidate(stmt, index))
            .collect();
        let helpers = Helpers::new(&candidates);
        for array in arrays {
            self.analyze_array(body, &candidates, &helpers, &array);
        }
    }
}

impl<'a> Visit<'a> for Analysis<'_, '_, 'a> {
    fn visit_function(&mut self, func: &Function<'a>, flags: ScopeFlags) {
        if let Some(body) = &func.body {
            self.analyze_function(&func.params, body, func.scope_id.get());
        }
        walk::walk_function(self, func, flags);
    }

    fn visit_arrow_function_expression(&mut self, arrow: &ArrowFunctionExpression<'a>) {
        if let Some(body) = arrow.body.as_function_body() {
            self.analyze_function(&arrow.params, body, arrow.scope_id.get());
        }
        walk::walk_arrow_function_expression(self, arrow);
    }
}

/// Declared once and never assigned.
fn is_fixed(scoping: &Scoping, symbol: SymbolId) -> bool {
    scoping.symbol_redeclarations(symbol).is_empty()
        && !scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .any(|&id| scoping.get_reference(id).is_write())
}

impl<'a> Analysis<'_, '_, 'a> {
    fn analyze_array(
        &mut self,
        body: &Body<'_, 'a>,
        candidates: &[DecoderCandidate<'_, 'a>],
        helpers: &Helpers<'_, '_, '_>,
        array: &StringArray,
    ) -> Option<()> {
        let scoping = self.scoping;
        let decoders: Vec<Decoder> = candidates
            .iter()
            .filter_map(|candidate| match_decoder(candidate, scoping, array, helpers))
            .take(MAX_DECODERS + 1)
            .collect();
        // A wrapper is only read through a decoder; a variable may also be
        // read directly.
        if decoders.len() > MAX_DECODERS || (decoders.is_empty() && array.declared_at.is_none()) {
            return None;
        }
        let helpers = || decoders.iter().filter_map(|decoder| decoder.helper);
        if !scoping.symbol_redeclarations(array.symbol).is_empty()
            || !decoders.iter().all(|decoder| is_fixed(scoping, decoder.symbol))
            || !helpers().all(|(helper, _)| is_fixed(scoping, helper))
        {
            return None;
        }

        let rotations: Vec<_> = body
            .statements
            .iter()
            .enumerate()
            .filter_map(|(index, stmt)| match stmt {
                Statement::ExpressionStatement(expr) => {
                    match_rotation(expr, scoping, array, &decoders).map(|rotation| (index, &**expr, rotation))
                }
                _ => None,
            })
            .collect();
        let mut array_uses: FxHashSet<ReferenceId> = array.own_refs.iter().copied().collect();
        array_uses.extend(decoders.iter().map(|decoder| decoder.array_ref));
        let mut strings = array.strings.clone();
        let rotation = match rotations.as_slice() {
            [] => None,
            [(index, stmt, rotation)] => {
                let steps = rotation.steps(&strings, &decoders, &mut self.budget.rotation_work)?;
                strings.rotate_left(steps);
                array_uses.insert(rotation.array_ref);
                Some((*index, *stmt, rotation.decoder.map(|decoder| &decoders[decoder])))
            }
            _ => return None,
        };
        // Only an array that a decoder reads or a proven rotation reorders is
        // obfuscation; a plain array of strings stays as written.
        if decoders.is_empty() && rotation.is_none() {
            return None;
        }

        // Statements up to here run no code but the rotation, so variables
        // they declare are set before any decoder call. A rotation must come
        // after the array variable it rotates and the decoder variable it calls.
        let prefix: Vec<&Statement<'_>> = body
            .statements
            .iter()
            .take_while(|stmt| {
                is_inert(stmt, scoping, body.scope) || rotation.is_some_and(|(_, rot, _)| is_statement(stmt, rot))
            })
            .collect();
        let after = |at: Option<usize>, index: usize| at.is_some_and(|at| at > index);
        if let Some((index, _, checksum_decoder)) = rotation
            && (index >= prefix.len()
                || after(array.declared_at, index)
                || checksum_decoder.is_some_and(|decoder| {
                    after(decoder.declared_at, index) || decoder.helper.is_some_and(|(_, at)| after(at, index))
                }))
        {
            return None;
        }
        let declarations = || {
            std::iter::once(array.declared_at)
                .chain(decoders.iter().map(|decoder| decoder.declared_at))
                .chain(helpers().map(|(_, at)| at))
        };
        if declarations().any(|at| at.is_some_and(|at| at >= prefix.len())) {
            return None;
        }
        // An imported module may call into this one before its body runs.
        let needs_order = rotation.is_some() || declarations().any(|at| at.is_some());
        if needs_order
            && body.function.is_none()
            && self
                .program
                .body
                .iter()
                .any(|stmt| matches!(stmt, Statement::ImportDeclaration(_)))
        {
            return None;
        }

        // Each analysis walks the whole body, so the walks share a budget.
        let span = body.function.map_or(self.program.span, |function| function.span);
        self.budget.walk_bytes = self.budget.walk_bytes.checked_sub(span.size() as usize)?;
        // Aliases declared in that prefix hold the decoder wherever they are read.
        let early_declarations = prefix
            .iter()
            .filter_map(|stmt| match stmt {
                Statement::VariableDeclaration(decl) => Some(address(&**decl)),
                _ => None,
            })
            .collect();
        let rotation_stmt = rotation.map(|(_, stmt, _)| address(stmt));
        let mut walker = Walker::new(scoping, &decoders, array, &strings, rotation_stmt, early_declarations);
        walker.inline_budget = self.budget.inline_bytes;
        if let Some(function) = body.function {
            walker.visit_function_body(function);
        } else {
            walker.script = self.program.source_type.is_script();
            walker.visit_program(self.program);
        }
        self.budget.inline_bytes = walker.inline_budget;
        walker.finish(array_uses, &self.shadowed, self.plan);
        Some(())
    }
}

fn is_statement(stmt: &Statement<'_>, expr: &ExpressionStatement<'_>) -> bool {
    matches!(stmt, Statement::ExpressionStatement(candidate) if address(&**candidate) == address(expr))
}

/// A statement of a body that runs no code: a function declaration, or a
/// variable declaration whose initialisers only create a function or an
/// array of string literals, or read a function the body declares.
fn is_inert(stmt: &Statement<'_>, scoping: &Scoping, scope: ScopeId) -> bool {
    match stmt {
        Statement::FunctionDeclaration(_) | Statement::EmptyStatement(_) => true,
        Statement::VariableDeclaration(decl) => {
            matches!(
                decl.kind,
                VariableDeclarationKind::Var | VariableDeclarationKind::Let | VariableDeclarationKind::Const
            ) && decl.declarations.iter().all(|declarator| match &declarator.init {
                None | Some(Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)) => true,
                Some(Expression::ArrayExpression(array)) => array
                    .elements
                    .iter()
                    .all(|element| matches!(element, ArrayExpressionElement::StringLiteral(_))),
                Some(Expression::Identifier(id)) => reference_symbol(scoping, id).is_some_and(|symbol| {
                    scoping.symbol_flags(symbol).is_function()
                        && scoping.symbol_scope_id(symbol) == scope
                        && scoping.symbol_redeclarations(symbol).is_empty()
                }),
                Some(_) => false,
            })
        }
        _ => false,
    }
}
