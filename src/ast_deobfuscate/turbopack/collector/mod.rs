use oxc_syntax::scope::ScopeId;
use oxc_syntax::symbol::SymbolId;
use oxc_traverse::TraverseCtx;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::ast_deobfuscate::default_export::{DefaultExport, is_minified};
use crate::ast_deobfuscate::project::{TurbopackFacts, TurbopackKeyName, TurbopackMangledExport, TurbopackReexport};
use crate::ast_deobfuscate::state::DeobfuscateState;

type Ctx<'a> = TraverseCtx<'a, DeobfuscateState>;

mod exports;
mod helpers;
mod runtime;
mod runtime_shapes;
mod traverse;

use runtime::{
    Arg, FunctionFacts, MESSAGE_BUILDERS, RUNTIME_CALLS, RUNTIME_MEMBERS, runtime_member_name, versioned_member_name,
};

/// Collects the desired name of every Turbopack binding, in priority order.
#[derive(Default)]
pub(super) struct NameCollector {
    /// `__turbopack_context__` parameters of the registered factories, with
    /// the factory's module ids.
    contexts: FxHashMap<SymbolId, Vec<String>>,
    /// The runtime's `Context` constructors and their prototype aliases.
    constructors: FxHashSet<SymbolId>,
    prototypes: FxHashSet<SymbolId>,
    plan: Vec<(SymbolId, String)>,
    planned: FxHashSet<SymbolId>,
    /// Locals exported as `default`, named after every other binding.
    defaults: Vec<DefaultExport>,
    with_scopes: Vec<ScopeId>,
    /// Functions installed under a [`RUNTIME_SPECIFIC_MEMBERS`] member, in
    /// order, named once the runtime is known.
    runtime_specific: Vec<(SymbolId, &'static str)>,
    node_runtime: bool,
    dev_runtime: bool,
    /// Runtime-only candidates (`(symbol, name)`), kept when the runtime is
    /// found: [`RUNTIME_FUNCTION_ANCHORS`] and error classes.
    runtime_candidates: Vec<(SymbolId, &'static str)>,
    /// Functions [`RUNTIME_FUNCTION_ANCHORS`] names, weaker than the runtime's
    /// structure ([`RUNTIME_CALLS`], members).
    anchor_candidates: Vec<(SymbolId, &'static str, bool)>,
    runtime_error_classes: Vec<(SymbolId, String)>,
    /// Values installed under a member [`versioned_member_name`] names.
    versioned_members: Vec<(SymbolId, &'static str, bool)>,
    /// Minified function declarations and functions assigned to a context
    /// member, by start offset, for [`RUNTIME_CALLS`] and [`versioned_member_name`].
    facts: FxHashMap<u32, FunctionFacts>,
    /// The [`Self::facts`] key of each minified function declaration.
    declared_functions: FxHashMap<SymbolId, u32>,
    /// `contextPrototype.<member> = function (…) {…}`: member and facts key.
    member_functions: Vec<(&'static str, u32)>,
    /// The [`Self::facts`] key of each enclosing function, if it has facts.
    fact_keys: Vec<Option<u32>>,
    /// Enclosing function declarations; `None` for other `function`s.
    functions: Vec<Option<SymbolId>>,
    /// `registerChunk` / `registerChunkList` and the name of the list each
    /// registers with `list.forEach(fn)`.
    register_fns: FxHashMap<SymbolId, &'static str>,
    /// Module ids loaded into locals with `__turbopack_context__.i/r(id)`.
    import_modules: FxHashMap<SymbolId, String>,
    /// `(module id, export key)` → export name, from `esmReexport` lists; a
    /// key read under two different names maps to `None`.
    reexport_names: FxHashMap<(String, String), Option<String>>,
    /// Locals exported under a mangled key: `(module ids, key, local)`.
    mangled_exports: Vec<(Vec<String>, String, SymbolId)>,
    /// `__turbopack_handle_async_dependencies__` parameters of async module bodies.
    async_handles: FxHashSet<SymbolId>,
    /// Asset modules (`ctx.q("/_next/static/media/a.png")`) by module id: the
    /// name for a local importing them.
    asset_modules: FxHashMap<String, String>,
    /// Minified functions calling `WebAssembly.instantiate*` / `compile*`, and
    /// locals a factory exports: the bundled `loadWasm.ts` helper's exports.
    wasm_functions: FxHashMap<SymbolId, &'static str>,
    exported_locals: FxHashSet<SymbolId>,
    /// `var _s = __turbopack_context__.k.signature()` handles not yet named.
    refresh_signatures: FxHashSet<SymbolId>,
    pub(super) found: Found,
}

/// What [`NameCollector`] recognized, for the phase log.
#[derive(Default)]
pub(super) struct Found {
    /// `TURBOPACK.push([…])` registrations and Node.js `module.exports = […]` chunks.
    pub registrations: usize,
    pub factories: usize,
    pub node_chunks: usize,
    pub chunk_lists: usize,
    pub node_entries: usize,
    /// The Node.js runtime's `module.exports = (sourcePath) => ({ m, c })`.
    pub node_runtime_export: bool,
    pub edge_entries: usize,
    pub worker_entrypoint: bool,
}

impl Found {
    /// The file is a Node.js chunk, entry or runtime: Node.js `require`s it as
    /// a `CommonJS` module (`nodejs/runtime/runtime-base.ts`, the Node.js
    /// entry's `require("…[turbopack]_runtime.js")`, and Next.js's server).
    pub(super) const fn is_commonjs(&self) -> bool {
        self.node_chunks > 0 || self.node_entries > 0 || self.node_runtime_export
    }

    pub(super) const fn is_empty(&self) -> bool {
        self.registrations == 0
            && self.chunk_lists == 0
            && self.node_entries == 0
            && self.edge_entries == 0
            && !self.worker_entrypoint
    }
}

impl NameCollector {
    /// The rename plan, plus the scopes containing a `with` statement.
    pub(super) fn into_plan(mut self) -> (Vec<(SymbolId, String)>, Vec<ScopeId>) {
        let specific = std::mem::take(&mut self.runtime_specific);
        for (index, &(symbol, member)) in specific.iter().enumerate() {
            let override_ = specific[..index].iter().any(|(_, m)| *m == member);
            if let Some(name) = runtime_member_name(member, self.node_runtime, self.dev_runtime, override_) {
                self.plan(symbol, name);
            }
        }
        if self.has_runtime() {
            let unknown = FunctionFacts::default();
            for (symbol, member, function) in std::mem::take(&mut self.versioned_members) {
                let facts = function.then(|| {
                    self.declared_functions
                        .get(&symbol)
                        .and_then(|key| self.facts.get(key))
                        .unwrap_or(&unknown)
                });
                if let Some(name) = versioned_member_name(member, facts) {
                    self.plan(symbol, name);
                }
            }
            let candidates = std::mem::take(&mut self.runtime_candidates);
            self.plan_unique(&candidates);
            self.plan_runtime_calls();
            let anchors: Vec<(SymbolId, &'static str)> = std::mem::take(&mut self.anchor_candidates)
                .into_iter()
                .filter(|(_, name, returned)| *returned || !MESSAGE_BUILDERS.contains(name))
                .map(|(symbol, name, _)| (symbol, name))
                .collect();
            self.plan_unique(&anchors);
            self.plan_runtime_calls();
            for (symbol, name) in std::mem::take(&mut self.runtime_error_classes) {
                self.plan(symbol, &name);
            }
        }
        for (symbol, name) in std::mem::take(&mut self.wasm_functions) {
            if self.exported_locals.contains(&symbol) {
                self.plan(symbol, name);
            }
        }
        for (symbol, name) in &mut self.plan {
            if let Some(asset) = self
                .import_modules
                .get(symbol)
                .and_then(|id| self.asset_modules.get(id))
            {
                name.clone_from(asset);
            }
        }
        for (ids, key, symbol) in std::mem::take(&mut self.mangled_exports) {
            let name = ids
                .iter()
                .find_map(|id| self.reexport_names.get(&(id.clone(), key.clone())).cloned().flatten());
            if let Some(name) = name {
                self.plan(symbol, &name);
            }
        }
        (self.plan, self.with_scopes)
    }

    /// Export names other files' `esmReexport` lists give module keys (see
    /// [`crate::ast_deobfuscate::project`]). The lists of this file still
    /// apply, and a key named differently here is not named.
    pub(super) fn seed_reexports(&mut self, reexports: &[TurbopackReexport]) {
        for reexport in reexports {
            self.reexport_names.insert(
                (reexport.module.clone(), reexport.key.clone()),
                Some(reexport.name.clone()),
            );
        }
    }

    /// What other files need to know about this one: the module ids of its
    /// factories, its `esmReexport` names, and its mangled export keys.
    pub(super) fn project_facts(&self) -> TurbopackFacts {
        let mut module_ids: Vec<String> = self.contexts.values().flatten().cloned().collect();
        module_ids.sort_unstable();
        module_ids.dedup();
        let mut reexports: Vec<_> = self
            .reexport_names
            .iter()
            .map(|((module, key), name)| TurbopackKeyName {
                module: module.clone(),
                key: key.clone(),
                name: name.clone(),
            })
            .collect();
        reexports.sort_unstable_by(|a, b| (&a.module, &a.key).cmp(&(&b.module, &b.key)));
        let mangled_exports = self
            .mangled_exports
            .iter()
            .map(|(modules, key, _)| TurbopackMangledExport {
                modules: modules.clone(),
                key: key.clone(),
            })
            .collect();
        TurbopackFacts {
            module_ids,
            reexports,
            mangled_exports,
        }
    }

    /// Plan each candidate whose symbol and name no other candidate claims,
    /// and whose name the plan does not give another symbol yet.
    fn plan_unique(&mut self, candidates: &[(SymbolId, &'static str)]) {
        for &(symbol, name) in candidates {
            let unique = candidates
                .iter()
                .all(|&(s, n)| (s == symbol) == (n == name) || (s != symbol && n != name));
            if unique && !self.plan.iter().any(|(s, n)| *s != symbol && n == name) {
                self.plan(symbol, name);
            }
        }
    }

    /// The runtime function name of a context member.
    fn member_role(&self, member: &str) -> Option<&'static str> {
        RUNTIME_MEMBERS
            .iter()
            .find(|(m, _)| *m == member)
            .map(|(_, name)| *name)
            .or_else(|| runtime_member_name(member, self.node_runtime, self.dev_runtime, false))
    }

    /// Name the functions that named runtime functions call in the one way
    /// [`RUNTIME_CALLS`] describes, until nothing changes.
    fn plan_runtime_calls(&mut self) {
        loop {
            let mut found = Vec::new();
            for &(caller_name, args, callee_name) in &RUNTIME_CALLS {
                if self.plan.iter().any(|(_, n)| n == callee_name) {
                    continue;
                }
                let declared = self
                    .plan
                    .iter()
                    .find(|(_, n)| n == caller_name)
                    .and_then(|(caller, _)| self.declared_functions.get(caller));
                let inline = || {
                    self.member_functions
                        .iter()
                        .find(|(member, _)| self.member_role(member) == Some(caller_name))
                        .map(|(_, key)| key)
                };
                let Some(facts) = declared.or_else(inline).and_then(|key| self.facts.get(key)) else {
                    continue;
                };
                let mut callees = facts.calls.iter().filter(|(_, shape)| {
                    shape.len() == args.len()
                        && shape
                            .iter()
                            .zip(args)
                            .all(|(have, want)| *want == Arg::Any || have == want)
                });
                if let Some(&(callee, _)) = callees.next()
                    && callees.all(|(other, _)| *other == callee)
                    && !self.planned.contains(&callee)
                {
                    found.push((callee, callee_name));
                }
            }
            let before = self.plan.len();
            for (symbol, name) in found {
                if !self.plan.iter().any(|(_, n)| n == name) {
                    self.plan(symbol, name);
                }
            }
            if self.plan.len() == before {
                return;
            }
        }
    }

    pub(super) fn has_runtime(&self) -> bool {
        !self.constructors.is_empty()
    }

    /// Plan a runtime name for `symbol` unless it already carries an
    /// authored (unminified) name, such as `devContextPrototype`.
    fn plan_runtime(&mut self, symbol: SymbolId, name: &str, ctx: &Ctx<'_>) {
        if is_minified(ctx.scoping().symbol_name(symbol)) {
            self.plan(symbol, name);
        }
    }

    fn plan(&mut self, symbol: SymbolId, name: &str) {
        if self.planned.insert(symbol) {
            self.plan.push((symbol, name.to_string()));
        }
    }

    fn plan_params(&mut self, params: Option<Vec<SymbolId>>, names: &[&str]) -> Option<SymbolId> {
        let params = params.filter(|params| params.len() <= names.len())?;
        for (symbol, name) in params.iter().zip(names) {
            self.plan(*symbol, name);
        }
        params.first().copied()
    }
}
