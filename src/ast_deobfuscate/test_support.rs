//! Shared test runners for the collect-then-inline proxy passes.

use oxc_allocator::Allocator;
use oxc_codegen::Codegen;
use oxc_parser::Parser;
use oxc_span::SourceType;
use oxc_syntax::symbol::SymbolId;
use oxc_traverse::{ReusableTraverseCtx, Traverse, traverse_mut_with_ctx};
use rustc_hash::FxHashMap;

use crate::ast_deobfuscate::{DeobfuscateState, semantic};

/// Runs `collector`, then the inliner built from its map, and returns the generated code.
pub fn run_collect_inline<C, I, T>(
    code: &str,
    mut collector: C,
    take: impl FnOnce(C) -> FxHashMap<SymbolId, T>,
    inliner: impl FnOnce(FxHashMap<SymbolId, T>) -> I,
) -> String
where
    C: for<'a> Traverse<'a, DeobfuscateState>,
    I: for<'a> Traverse<'a, DeobfuscateState>,
{
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, code, SourceType::mjs()).parse();
    let mut program = ret.program;
    let scoping = semantic::scoping(&program);
    let mut ctx = ReusableTraverseCtx::new(DeobfuscateState::new(), scoping, &allocator);
    traverse_mut_with_ctx(&mut collector, &mut program, &mut ctx);
    let map = take(collector);
    if !map.is_empty() {
        let mut inliner = inliner(map);
        let scoping = semantic::scoping(&program);
        let mut ctx = ReusableTraverseCtx::new(DeobfuscateState::new(), scoping, &allocator);
        traverse_mut_with_ctx(&mut inliner, &mut program, &mut ctx);
    }
    Codegen::new().build(&program).code
}

/// Checks that a proxy defined inside `f` is inlined there, while a same-named
/// parameter of an unrelated `g` keeps its call.
pub fn assert_same_name_in_another_scope_is_untouched(
    run: impl Fn(&str) -> String,
    code: &str,
    inlined: &str,
    untouched: &str,
) {
    let out = run(code);
    assert!(out.contains(inlined), "got: {out}");
    assert!(out.contains(untouched), "got: {out}");
}
