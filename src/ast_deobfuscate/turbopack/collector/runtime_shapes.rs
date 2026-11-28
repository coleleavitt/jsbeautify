use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, CallExpression, Expression, Function, ObjectPropertyKind,
    Statement,
};
use oxc_syntax::symbol::SymbolId;
use oxc_traverse::Ancestor;

use crate::ast_deobfuscate::default_export::is_minified;
use crate::ast_deobfuscate::webpack::shapes::{resolve, resolve_expr, simple_params};

use crate::ast_deobfuscate::turbopack::shapes::{edge_entry, global_name, global_target_name};

use super::helpers::{object_method, object_property, this_assignment};
use super::runtime::{Arg, RUNTIME_FUNCTION_ANCHORS, RUNTIME_MEMBERS, RUNTIME_SPECIFIC_MEMBERS};
use super::{Ctx, NameCollector};

impl NameCollector {
    /// `module.exports = (sourcePath) => ({ m: (id) => getOrInstantiateRuntimeModule(sourcePath, id),
    /// c: (chunkData) => loadRuntimeChunk(sourcePath, chunkData) })`: what a Node.js entry's
    /// `require("…[turbopack]_runtime.js")` returns (`nodejs/runtime/build-base.ts`, `dev-base.ts`).
    pub(super) fn plan_node_runtime_export(&mut self, assign: &AssignmentExpression<'_>, ctx: &Ctx<'_>) -> bool {
        let AssignmentTarget::StaticMemberExpression(target) = &assign.left else {
            return false;
        };
        if target.property.name != "exports"
            || !matches!(&target.object, Expression::Identifier(id) if id.name == "module")
        {
            return false;
        }
        let Expression::ArrowFunctionExpression(export) = assign.right.without_parentheses() else {
            return false;
        };
        let Some(Expression::ObjectExpression(api)) = export.body.as_expression().map(Expression::without_parentheses)
        else {
            return false;
        };
        let Some(&[source_path]) = simple_params(&export.params).as_deref() else {
            return false;
        };
        let mut found = false;
        for prop in &api.properties {
            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                continue;
            };
            let name = if prop.key.is_specific_static_name("m") {
                "getOrInstantiateRuntimeModule"
            } else if prop.key.is_specific_static_name("c") {
                "loadRuntimeChunk"
            } else {
                continue;
            };
            let Expression::ArrowFunctionExpression(method) = prop.value.without_parentheses() else {
                continue;
            };
            if let Some(Expression::CallExpression(call)) =
                method.body.as_expression().map(Expression::without_parentheses)
                && call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .and_then(|a| resolve_expr(a, ctx))
                    == Some(source_path)
                && let Some(symbol) = resolve_expr(&call.callee, ctx)
            {
                self.plan(symbol, name);
                found = true;
            }
        }
        if found {
            self.node_runtime = true;
            self.found.node_runtime_export = true;
            self.plan(source_path, "sourcePath");
        }
        found
    }

    /// `Object.assign(self, { TURBOPACK_NEXT_CHUNK_URLS: chunkUrls, TURBOPACK_ASSET_SUFFIX: param(1), … })`
    /// in the worker entrypoint (`turbopack-browser/src/ecmascript/worker.rs`).
    pub(super) fn plan_worker_globals(&mut self, call: &CallExpression<'_>, ctx: &Ctx<'_>) {
        let [Argument::Identifier(target), Argument::ObjectExpression(globals)] = call.arguments.as_slice() else {
            return;
        };
        let Expression::StaticMemberExpression(callee) = call.callee.without_parentheses() else {
            return;
        };
        if callee.property.name != "assign"
            || !matches!(&callee.object, Expression::Identifier(object) if object.name == "Object")
            || target.name != "self"
        {
            return;
        }
        let mut found = false;
        for prop in &globals.properties {
            let ObjectPropertyKind::ObjectProperty(prop) = prop else {
                continue;
            };
            if prop.key.is_specific_static_name("TURBOPACK_NEXT_CHUNK_URLS") {
                found = true;
                if let Some(symbol) = resolve_expr(&prop.value, ctx) {
                    self.plan(symbol, "chunkUrls");
                }
            } else if prop.key.is_specific_static_name("TURBOPACK_ASSET_SUFFIX")
                && let Expression::CallExpression(param) = prop.value.without_parentheses()
                && let Some(symbol) = resolve_expr(&param.callee, ctx)
            {
                self.plan(symbol, "param");
            }
        }
        self.found.worker_entrypoint |= found;
    }

    /// `self._ENTRIES["middleware_<page>"] = new Proxy(modProm, { get(innerModProm, name) {…} })`.
    pub(super) fn plan_edge_entry(&mut self, assign: &AssignmentExpression<'_>, ctx: &Ctx<'_>) -> bool {
        let Some((_, proxy)) = edge_entry(assign) else {
            return false;
        };
        self.found.edge_entries += 1;
        if let Some(symbol) = proxy.arguments[0].as_expression().and_then(|e| resolve_expr(e, ctx)) {
            self.plan(symbol, "modProm");
        }
        if let Some(Expression::ObjectExpression(handler)) =
            proxy.arguments[1].as_expression().map(Expression::without_parentheses)
            && let Some(get) = object_method(handler, "get")
        {
            self.plan_params(simple_params(&get.params), &["innerModProm", "name"]);
        }
        true
    }

    /// `G = { push: registerChunk }` for the chunk loading global (and
    /// `{G}_CHUNK_LISTS = { push: registerChunkList }`) at the end of the
    /// browser runtime (`turbopack-ecmascript-runtime/src/browser_runtime.rs`).
    pub(super) fn plan_registry_push(&mut self, assign: &AssignmentExpression<'_>, ctx: &Ctx<'_>) {
        let Some(global) = global_target_name(&assign.left) else {
            return;
        };
        let Expression::ObjectExpression(object) = assign.right.without_parentheses() else {
            return;
        };
        let [ObjectPropertyKind::ObjectProperty(push)] = object.properties.as_slice() else {
            return;
        };
        if !push.key.is_specific_static_name("push") {
            return;
        }
        let Some(symbol) = resolve_expr(&push.value, ctx).filter(|&s| is_minified(ctx.scoping().symbol_name(s))) else {
            return;
        };
        let (name, list) = if global.ends_with("_CHUNK_LISTS") {
            ("registerChunkList", "chunkListsToRegister")
        } else if global.starts_with("TURBOPACK") && !global.contains("_CHUNK_") {
            ("registerChunk", "chunksToRegister")
        } else {
            return;
        };
        self.plan(symbol, name);
        self.register_fns.insert(symbol, list);
    }

    /// Runtime singletons recognized by their shape: `BACKEND` /
    /// `DEV_BACKEND` (`browser/runtime/dom/*-backend-dom.ts`), the
    /// `CHUNK_UPDATE_LISTENERS` queue and the dummy refresh context.
    pub(super) fn singleton_name(init: &Expression<'_>) -> Option<&'static str> {
        let Expression::ObjectExpression(object) = init.without_parentheses() else {
            return None;
        };
        let has = |name: &str| object_property(object, name).is_some();
        if has("registerChunk") && has("loadChunkCached") {
            return Some("BACKEND");
        }
        if has("unloadChunk") && has("reloadChunk") {
            return Some("DEV_BACKEND");
        }
        if has("register") && has("signature") && has("registerExports") {
            return Some("DUMMY_REFRESH_CONTEXT");
        }
        let [ObjectPropertyKind::ObjectProperty(push)] = object.properties.as_slice() else {
            return None;
        };
        let Expression::ArrowFunctionExpression(arrow) = push.value.without_parentheses() else {
            return None;
        };
        let Some(Expression::CallExpression(call)) = arrow.get_expression().map(Expression::without_parentheses) else {
            return None;
        };
        let Expression::StaticMemberExpression(queue) = call.callee.without_parentheses() else {
            return None;
        };
        (push.key.is_specific_static_name("push")
            && queue.property.name == "push"
            && global_name(&queue.object).is_some_and(|g| g.ends_with("_CHUNK_UPDATE_LISTENERS")))
        .then_some("CHUNK_UPDATE_LISTENERS")
    }

    pub(super) fn is_prototype(&self, expr: &Expression<'_>, ctx: &Ctx<'_>) -> bool {
        match expr.without_parentheses() {
            Expression::Identifier(id) => resolve(id, ctx).is_some_and(|symbol| self.prototypes.contains(&symbol)),
            Expression::StaticMemberExpression(member) => {
                member.property.name == "prototype"
                    && resolve_expr(&member.object, ctx).is_some_and(|symbol| self.constructors.contains(&symbol))
            }
            _ => false,
        }
    }

    /// `function DevContext(module, exports, refresh) { Context.call(this, module, exports); this.k = refresh }`
    /// (`browser/runtime/base/dev-base.ts`).
    pub(super) fn dev_context_refresh(&self, func: &Function<'_>, ctx: &Ctx<'_>) -> Option<SymbolId> {
        let params = simple_params(&func.params)?;
        let [module, exports, refresh] = params.as_slice() else {
            return None;
        };
        let mut expressions = Vec::new();
        for statement in &func.body.as_ref()?.statements {
            let Statement::ExpressionStatement(stmt) = statement else {
                return None;
            };
            match &stmt.expression {
                Expression::SequenceExpression(seq) => expressions.extend(seq.expressions.iter()),
                expr => expressions.push(expr),
            }
        }
        let [Expression::CallExpression(call), assignment] = expressions.as_slice() else {
            return None;
        };
        let Expression::StaticMemberExpression(callee) = call.callee.without_parentheses() else {
            return None;
        };
        let args: Option<Vec<_>> = call.arguments.iter().map(Argument::as_expression).collect();
        let calls_context = callee.property.name == "call"
            && resolve_expr(&callee.object, ctx).is_some_and(|symbol| self.constructors.contains(&symbol))
            && matches!(args.as_deref(), Some([Expression::ThisExpression(_), m, e])
                if resolve_expr(m, ctx) == Some(*module) && resolve_expr(e, ctx) == Some(*exports));
        (calls_context && this_assignment(assignment, ctx) == Some(("k", *refresh))).then_some(*refresh)
    }

    /// The member of `contextPrototype.<member> = function (…) {…}` when the
    /// function being entered is that one (a minifier inlines runtime functions so).
    pub(super) fn member_function(&self, ctx: &Ctx<'_>) -> Option<&'static str> {
        let Ancestor::AssignmentExpressionRight(assign) = ctx.parent() else {
            return None;
        };
        let AssignmentTarget::StaticMemberExpression(target) = assign.left() else {
            return None;
        };
        if !self.is_prototype(&target.object, ctx) {
            return None;
        }
        let member = target.property.name.as_str();
        RUNTIME_MEMBERS
            .iter()
            .map(|(m, _)| *m)
            .chain(RUNTIME_SPECIFIC_MEMBERS)
            .find(|m| *m == member)
    }

    /// `f(a, this.m, …)` inside a function with facts, for [`RUNTIME_CALLS`].
    pub(super) fn record_call(&mut self, call: &CallExpression<'_>, ctx: &Ctx<'_>) {
        let Some(Some(function)) = self.fact_keys.last() else {
            return;
        };
        let Some(facts) = self.facts.get(function) else { return };
        let Some(callee) = resolve_expr(&call.callee, ctx).filter(|&s| is_minified(ctx.scoping().symbol_name(s)))
        else {
            return;
        };
        let is_this_module = |expr: &Expression<'_>| {
            matches!(expr.without_parentheses(), Expression::StaticMemberExpression(m)
                if m.property.name == "m" && matches!(m.object, Expression::ThisExpression(_)))
        };
        let shape = call
            .arguments
            .iter()
            .map(|arg| match arg.as_expression().map(Expression::without_parentheses) {
                Some(expr) if is_this_module(expr) => Arg::ThisModule,
                Some(Expression::StaticMemberExpression(m)) if m.property.name == "id" && is_this_module(&m.object) => {
                    Arg::ThisModuleId
                }
                Some(expr) => resolve_expr(expr, ctx)
                    .and_then(|symbol| facts.params.iter().position(|&p| p == symbol))
                    .map_or(Arg::Any, Arg::Param),
                None => Arg::Any,
            })
            .collect();
        if let Some(facts) = self.facts.get_mut(function) {
            facts.calls.push((callee, shape));
        }
    }

    /// `returned`: the message is the value of a `return` statement.
    pub(super) fn anchor(&mut self, text: &str, returned: bool) {
        if let Some(Some(symbol)) = self.functions.last()
            && let Some((_, name)) = RUNTIME_FUNCTION_ANCHORS.iter().find(|(anchor, _)| *anchor == text)
        {
            self.anchor_candidates.push((*symbol, name, returned));
        }
    }
}
