use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, AssignmentExpression, AssignmentOperator, AssignmentTarget, BindingPattern,
    CallExpression, Class, Expression, Function, NewExpression, ObjectExpression, Program, SimpleAssignmentTarget,
    Statement, StaticMemberExpression, StringLiteral, TemplateLiteral, VariableDeclarator, WithStatement,
};
use oxc_str::JSStr;
use oxc_syntax::identifier::is_identifier_name;
use oxc_traverse::{Ancestor, Traverse};

use crate::ast_deobfuscate::default_export::{default_export_names, is_minified};
use crate::ast_deobfuscate::state::DeobfuscateState;
use crate::ast_deobfuscate::webpack::shapes::{resolve, resolve_expr, simple_params};

use crate::ast_deobfuscate::turbopack::shapes::{
    asset_path, async_loader, chunk_list, global_name, node_entry_runtime, program_node_chunk, registration,
};

use super::helpers::{
    WORKER_ABORT_MESSAGES, chunk_base_path_fallback, error_class_name, is_context_constructor, object_property,
    worker_param_source,
};
use super::runtime::{
    ASYNC_BODY_PARAMS, FunctionFacts, NODE_RUNTIME_CONSTANTS, NODE_RUNTIME_MEMBERS, RUNTIME_MEMBERS,
    RUNTIME_SPECIFIC_MEMBERS, VERSIONED_MEMBERS,
};
use super::{Ctx, NameCollector};

impl<'a> Traverse<'a, DeobfuscateState> for NameCollector {
    fn exit_program(&mut self, program: &mut Program<'a>, ctx: &mut Ctx<'a>) {
        let defaults = std::mem::take(&mut self.defaults);
        for (symbol, name) in default_export_names(program, ctx.scoping(), defaults) {
            self.plan(symbol, &name);
        }
    }

    fn enter_function(&mut self, func: &mut Function<'a>, ctx: &mut Ctx<'a>) {
        let symbol = func.id.as_ref().and_then(|id| id.symbol_id.get());
        let anchored = func.is_declaration() && func.id.as_ref().is_some_and(|id| is_minified(&id.name));
        self.functions.push(symbol.filter(|_| anchored));
        let member = self.member_function(ctx);
        let key = (anchored || member.is_some()).then_some(func.span.start);
        self.fact_keys.push(key);
        if let Some(key) = key {
            self.facts.insert(
                key,
                FunctionFacts {
                    params: simple_params(&func.params).unwrap_or_default(),
                    ..FunctionFacts::default()
                },
            );
            if let Some(member) = member {
                self.member_functions.push((member, key));
            }
        }
        let Some(symbol) = symbol else { return };
        if anchored {
            self.declared_functions.insert(symbol, func.span.start);
        }
        if is_context_constructor(func, ctx) {
            self.constructors.insert(symbol);
            self.plan(symbol, "Context");
        } else if !self.constructors.is_empty()
            && let Some(refresh) = self.dev_context_refresh(func, ctx)
        {
            self.dev_runtime = true;
            self.plan_runtime(symbol, "DevContext", ctx);
            self.plan_runtime(refresh, "refresh", ctx);
        }
    }

    fn exit_function(&mut self, _func: &mut Function<'a>, _ctx: &mut Ctx<'a>) {
        self.functions.pop();
        self.fact_keys.pop();
    }

    /// `let f = (…) => …` with a minified `f`: a runtime function a minifier
    /// turned into an arrow.
    fn enter_arrow_function_expression(&mut self, arrow: &mut ArrowFunctionExpression<'a>, ctx: &mut Ctx<'a>) {
        let symbol = match ctx.parent() {
            Ancestor::VariableDeclaratorInit(decl) => match decl.id() {
                BindingPattern::BindingIdentifier(id) if is_minified(&id.name) => id.symbol_id.get(),
                _ => None,
            },
            _ => None,
        };
        let key = symbol.map(|_| arrow.span.start);
        self.fact_keys.push(key);
        if let (Some(symbol), Some(key)) = (symbol, key) {
            self.declared_functions.insert(symbol, key);
            self.facts.insert(
                key,
                FunctionFacts {
                    params: simple_params(&arrow.params).unwrap_or_default(),
                    ..FunctionFacts::default()
                },
            );
        }
    }

    fn exit_arrow_function_expression(&mut self, _arrow: &mut ArrowFunctionExpression<'a>, _ctx: &mut Ctx<'a>) {
        self.fact_keys.pop();
    }

    fn enter_class(&mut self, class: &mut Class<'a>, _ctx: &mut Ctx<'a>) {
        if let Some(id) = &class.id
            && is_minified(&id.name)
            && let Some(symbol) = id.symbol_id.get()
            && let Some(name) = error_class_name(class)
        {
            self.runtime_error_classes.push((symbol, name.to_string()));
        }
    }

    fn enter_string_literal(&mut self, lit: &mut StringLiteral<'a>, ctx: &mut Ctx<'a>) {
        if let Some(value) = lit.value.as_str() {
            self.anchor(value, matches!(ctx.parent(), Ancestor::ReturnStatementArgument(_)));
        }
    }

    fn enter_template_literal(&mut self, lit: &mut TemplateLiteral<'a>, ctx: &mut Ctx<'a>) {
        if let Some(quasis) = lit
            .quasis
            .iter()
            .map(|q| q.value.cooked.and_then(JSStr::as_str))
            .collect::<Option<Vec<&str>>>()
        {
            self.anchor(
                &quasis.join("${}"),
                matches!(ctx.parent(), Ancestor::ReturnStatementArgument(_)),
            );
        }
    }

    /// Development runtimes read `globalThis.__turbopack_server_hmr_*` (Node.js)
    /// and the React Refresh hooks; the latter name `runModuleExecutionHooks`.
    fn enter_static_member_expression(&mut self, member: &mut StaticMemberExpression<'a>, _ctx: &mut Ctx<'a>) {
        let property = member.property.name.as_str();
        // `turbopack-wasm/js/src/*/loadWasm.ts`: `instantiate` and `compileModule`.
        if matches!(&member.object, Expression::Identifier(id) if id.name == "WebAssembly")
            && let Some(Some(function)) = self.functions.last()
        {
            match property {
                "instantiate" | "instantiateStreaming" => {
                    self.wasm_functions.insert(*function, "instantiate");
                }
                "compile" | "compileStreaming" => {
                    self.wasm_functions.insert(*function, "compileModule");
                }
                _ => {}
            }
        }
        if !matches!(&member.object, Expression::Identifier(id) if matches!(id.name.as_str(), "globalThis" | "self")) {
            return;
        }
        if property.starts_with("__turbopack_server_hmr_") || property.ends_with("_CHUNK_UPDATE_LISTENERS") {
            self.dev_runtime = true;
        } else if property == "$RefreshInterceptModuleExecution$"
            && let Some(Some(symbol)) = self.functions.last()
        {
            self.dev_runtime = true;
            self.runtime_candidates.push((*symbol, "runModuleExecutionHooks"));
        }
    }

    fn enter_program(&mut self, program: &mut Program<'a>, _ctx: &mut Ctx<'a>) {
        if let Some(registration) = program_node_chunk(program) {
            self.found.node_chunks += 1;
            self.plan_factories(registration);
        }
        // `var RUNTIME_PUBLIC_PATH = "server/chunks/[turbopack]_runtime.js", RELATIVE_ROOT_PATH = "..", ASSET_PREFIX = "/";`
        // opens the Node.js runtime (`turbopack-nodejs/src/ecmascript/node/entry/runtime.rs`).
        if let Some(Statement::VariableDeclaration(decl)) = program.body.first()
            && let [public, root, prefix, ..] = decl.declarations.as_slice()
            && matches!(&public.init, Some(Expression::StringLiteral(path)) if path.value.ends_with("_runtime.js"))
            && [root, prefix]
                .iter()
                .all(|d| matches!(d.init, Some(Expression::StringLiteral(_))))
        {
            for (declarator, name) in [public, root, prefix].into_iter().zip(NODE_RUNTIME_CONSTANTS) {
                if let BindingPattern::BindingIdentifier(id) = &declarator.id
                    && is_minified(&id.name)
                    && let Some(symbol) = id.symbol_id.get()
                {
                    self.runtime_candidates.push((symbol, name));
                }
            }
        }
    }

    fn enter_object_expression(&mut self, object: &mut ObjectExpression<'a>, ctx: &mut Ctx<'a>) {
        // `{ register: globalThis.$RefreshReg$, signature: …, registerExports: registerExportsAndSetupBoundaryForReactRefresh }`
        if object_property(object, "register")
            .and_then(global_name)
            .is_some_and(|g| g == "$RefreshReg$")
            && let Some(symbol) = object_property(object, "registerExports").and_then(|e| resolve_expr(e, ctx))
        {
            self.runtime_candidates
                .push((symbol, "registerExportsAndSetupBoundaryForReactRefresh"));
        }
    }

    fn enter_new_expression(&mut self, new: &mut NewExpression<'a>, ctx: &mut Ctx<'a>) {
        if let Some(Some(function)) = self.fact_keys.last()
            && let Expression::Identifier(callee) = &new.callee
            && resolve(callee, ctx).is_none()
            && let Some(name) = ["Blob", "Worker", "SharedWorker"]
                .into_iter()
                .find(|n| callee.name == *n)
            && let Some(facts) = self.facts.get_mut(function)
        {
            facts.constructs.insert(name);
        }
    }

    fn enter_call_expression(&mut self, call: &mut CallExpression<'a>, ctx: &mut Ctx<'a>) {
        self.record_call(call, ctx);
        if let Some(registration) = registration(call) {
            self.plan_factories(registration);
            return;
        }
        if chunk_list(call).is_some() {
            self.found.chunk_lists += 1;
            return;
        }
        self.plan_worker_globals(call, ctx);
        if let [Argument::StringLiteral(message)] = call.arguments.as_slice()
            && message
                .value
                .as_str()
                .is_some_and(|message| WORKER_ABORT_MESSAGES.contains(&message))
            && let Some(symbol) = resolve_expr(&call.callee, ctx)
        {
            self.plan(symbol, "abort");
        }
        // `chunksToRegister.forEach(registerChunk)`
        if let Expression::StaticMemberExpression(callee) = call.callee.without_parentheses()
            && callee.property.name == "forEach"
            && let [Argument::Identifier(each)] = call.arguments.as_slice()
            && let Some(list) = resolve(each, ctx).and_then(|symbol| self.register_fns.get(&symbol).copied())
            && let Some(symbol) = resolve_expr(&callee.object, ctx)
        {
            self.plan_runtime(symbol, list, ctx);
        }
        // `_s(Component, "hash", …)` names a React Refresh signature handle.
        if let Some(handle) = resolve_expr(&call.callee, ctx)
            && self.refresh_signatures.contains(&handle)
            && let Some(Expression::Identifier(component)) = call.arguments.first().and_then(Argument::as_expression)
            && call.arguments.len() >= 2
        {
            self.refresh_signatures.remove(&handle);
            self.plan(handle, &format!("refreshSig_{}", component.name));
        }
        if self.refresh_method(&call.callee, ctx) == Some("register")
            && let [Argument::Identifier(handle), Argument::StringLiteral(id)] = call.arguments.as_slice()
            && let Some(id) = id.value.as_str()
            && is_identifier_name(id)
            && let Some(symbol) = resolve(handle, ctx)
        {
            self.plan(symbol, &format!("refreshReg_{id}"));
        }

        match self.context_member(&call.callee, ctx) {
            Some("s") => {
                if let Some(Argument::ArrayExpression(list)) = call.arguments.first() {
                    self.plan_exports(call, list, ctx);
                }
            }
            Some("S") => {
                if let Some(Argument::ArrayExpression(list)) = call.arguments.first() {
                    self.record_reexports(list, ctx);
                }
            }
            Some("a") => {
                let body = call.arguments.first().and_then(Argument::as_expression);
                let params = match body.map(Expression::without_parentheses) {
                    Some(Expression::ArrowFunctionExpression(arrow)) if arrow.r#async => simple_params(&arrow.params),
                    Some(Expression::FunctionExpression(func)) if func.r#async && !func.generator => {
                        simple_params(&func.params)
                    }
                    _ => None,
                };
                if let Some(handle) = self.plan_params(params, &ASYNC_BODY_PARAMS) {
                    self.async_handles.insert(handle);
                }
            }
            Some("v") => {
                if let Some(value) = call.arguments.first().and_then(Argument::as_expression) {
                    if let Some(loader) = async_loader(value)
                        && let Some(symbol) = loader.parent_import.symbol_id.get()
                    {
                        self.plan(symbol, "parentImport");
                    } else {
                        self.record_asset(call, asset_path(value), ctx);
                    }
                }
            }
            Some("q") => {
                let path = match call.arguments.as_slice() {
                    [Argument::StringLiteral(path)] => path.value.as_str(),
                    _ => None,
                };
                self.record_asset(call, path, ctx);
            }
            _ => {}
        }
    }

    fn enter_variable_declarator(&mut self, decl: &mut VariableDeclarator<'a>, ctx: &mut Ctx<'a>) {
        let BindingPattern::BindingIdentifier(id) = &decl.id else {
            return;
        };
        let (Some(symbol), Some(init)) = (id.symbol_id.get(), decl.init.as_ref()) else {
            return;
        };
        if let Some((name, module)) = self.import_name(init, ctx) {
            if name.starts_with("requireContext") && !is_minified(&id.name) {
                return;
            }
            if let Some(module) = module {
                self.import_modules.insert(symbol, module);
            }
            self.plan(symbol, &name);
        } else if let Expression::CallExpression(call) = init.without_parentheses()
            && call.arguments.is_empty()
            && self.refresh_method(&call.callee, ctx) == Some("signature")
        {
            self.refresh_signatures.insert(symbol);
        } else if let Expression::CallExpression(call) = init.without_parentheses()
            && let [Argument::ArrayExpression(_)] = call.arguments.as_slice()
            && resolve_expr(&call.callee, ctx).is_some_and(|handle| self.async_handles.contains(&handle))
        {
            // `var D = handle([a, b]); [a, b] = D.then ? (await D)() : D;`
            // (`turbopack-ecmascript/src/references/async_module.rs`).
            self.plan(symbol, "__turbopack_async_dependencies__");
        } else if let Some(fallback) = chunk_base_path_fallback(init) {
            // `RUNTIME_CHUNK_BASE_PATH = typeof TURBOPACK_CHUNK_BASE_PATH === "string" ? TURBOPACK_CHUNK_BASE_PATH : CHUNK_BASE_PATH`
            if is_minified(&id.name) {
                self.runtime_candidates.push((symbol, "RUNTIME_CHUNK_BASE_PATH"));
            }
            if let Some(base) = resolve_expr(fallback, ctx).filter(|&s| is_minified(ctx.scoping().symbol_name(s))) {
                self.runtime_candidates.push((base, "CHUNK_BASE_PATH"));
            }
        } else if node_entry_runtime(init).is_some() {
            self.found.node_entries += 1;
        } else if let Some(params) = worker_param_source(init, ctx) {
            self.plan(symbol, "param");
            self.plan(params, "params");
        } else if let Some(name) = Self::singleton_name(init) {
            if is_minified(&id.name) {
                self.runtime_candidates.push((symbol, name));
            }
        } else if !self.constructors.is_empty() && self.is_prototype(init, ctx) {
            self.prototypes.insert(symbol);
            self.plan_runtime(symbol, "contextPrototype", ctx);
        }
    }

    /// `contextPrototype.i = esmImport` in the runtime chunk, the Node.js
    /// runtime's export, the runtime's registry and singletons, and the
    /// Next.js edge wrapper.
    fn enter_assignment_expression(&mut self, assign: &mut AssignmentExpression<'a>, ctx: &mut Ctx<'a>) {
        if assign.operator != AssignmentOperator::Assign || self.plan_edge_entry(assign, ctx) {
            return;
        }
        if let AssignmentTarget::AssignmentTargetIdentifier(target) = &assign.left
            && let Some(name) = Self::singleton_name(&assign.right)
            && let Some(symbol) = resolve(target, ctx)
        {
            if is_minified(ctx.scoping().symbol_name(symbol)) {
                self.runtime_candidates.push((symbol, name));
            }
            return;
        }
        // `script.crossOrigin = CROSS_ORIGIN` (`browser/runtime/dom/runtime-backend-dom.ts`).
        if let AssignmentTarget::StaticMemberExpression(target) = &assign.left
            && target.property.name == "crossOrigin"
            && let Some(symbol) = resolve_expr(&assign.right, ctx)
            && is_minified(ctx.scoping().symbol_name(symbol))
        {
            self.runtime_candidates.push((symbol, "CROSS_ORIGIN"));
        }
        if self.constructors.is_empty() {
            return;
        }
        self.plan_registry_push(assign, ctx);
        if self.plan_node_runtime_export(assign, ctx) {
            return;
        }
        let Some(SimpleAssignmentTarget::StaticMemberExpression(member)) = assign.left.as_simple_assignment_target()
        else {
            return;
        };
        if !self.is_prototype(&member.object, ctx) {
            return;
        }
        let member_name = member.property.name.as_str();
        self.node_runtime |= NODE_RUNTIME_MEMBERS.contains(&member_name);
        let symbol = resolve_expr(&assign.right, ctx);
        let function = assign.right.without_parentheses().is_function()
            || symbol.is_some_and(|s| ctx.scoping().symbol_flags(s).is_function());
        if member_name == "w" && !function {
            // `RUNTIME_ROOT`; older browser runtimes install `loadWebAssembly` here.
            self.node_runtime = true;
        }
        let Some(symbol) = symbol else {
            return;
        };
        if !is_minified(ctx.scoping().symbol_name(symbol)) {
            return;
        }
        if let Some((_, name)) = RUNTIME_MEMBERS.iter().find(|(m, _)| *m == member_name) {
            self.plan(symbol, name);
        } else if let Some(member) = RUNTIME_SPECIFIC_MEMBERS.iter().find(|m| **m == member_name) {
            self.runtime_specific.push((symbol, member));
        } else if let Some(member) = VERSIONED_MEMBERS.iter().find(|m| **m == member_name) {
            self.versioned_members.push((symbol, member, function));
        }
    }

    fn enter_with_statement(&mut self, _stmt: &mut WithStatement<'a>, ctx: &mut Ctx<'a>) {
        self.with_scopes.push(ctx.current_scope_id());
    }
}
