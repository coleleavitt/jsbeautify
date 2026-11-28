use oxc_ast::ast::{Argument, ArrayExpression, CallExpression, Expression};

use crate::ast_deobfuscate::default_export::DefaultExport;
use crate::ast_deobfuscate::webpack::shapes::{getter_target, resolve, resolve_expr, simple_params};

use crate::ast_deobfuscate::turbopack::shapes::{
    EsmBinding, Payload, ReexportSource, Registration, esm_bindings, factory_params, module_id, module_ident,
    reexport_groups,
};

use super::helpers::{has_mangled_keys, is_recoverable_export_name};
use super::runtime::FACTORY_PARAMS;
use super::{Ctx, NameCollector};

impl NameCollector {
    pub(super) fn is_context(&self, expr: &Expression<'_>, ctx: &Ctx<'_>) -> bool {
        resolve_expr(expr, ctx).is_some_and(|symbol| self.contexts.contains_key(&symbol))
    }

    pub(super) fn context_member<'b>(&self, callee: &'b Expression<'_>, ctx: &Ctx<'_>) -> Option<&'b str> {
        let Expression::StaticMemberExpression(member) = callee.without_parentheses() else {
            return None;
        };
        self.is_context(&member.object, ctx)
            .then_some(member.property.name.as_str())
    }

    /// The factory of `call`, `ctx.q(path)` / `ctx.v(path)`, is an asset module.
    pub(super) fn record_asset(&mut self, call: &CallExpression<'_>, path: Option<&str>, ctx: &Ctx<'_>) {
        let Some(path) = path else { return };
        let file = path.rsplit('/').next().unwrap_or(path);
        if !file.contains('.') {
            return;
        }
        let name = format!("asset_{}", module_ident(file));
        for id in self.export_modules(call, ctx) {
            self.asset_modules.insert(id, name.clone());
        }
    }

    /// `register` / `signature` in `__turbopack_context__.k.<method>(…)`: React
    /// Refresh, which `turbopack-ecmascript/src/transform/mod.rs` configures
    /// as SWC's `refresh_reg` / `refresh_sig` in development.
    pub(super) fn refresh_method<'b>(&self, callee: &'b Expression<'_>, ctx: &Ctx<'_>) -> Option<&'b str> {
        let Expression::StaticMemberExpression(method) = callee.without_parentheses() else {
            return None;
        };
        let Expression::StaticMemberExpression(refresh) = method.object.without_parentheses() else {
            return None;
        };
        (refresh.property.name == "k" && self.is_context(&refresh.object, ctx)).then_some(method.property.name.as_str())
    }

    /// The bindings of `__turbopack_context__.s(list, id?)`, where `id` names a
    /// module scope-hoisted into this factory; otherwise the factory's own.
    /// Mangled production keys are not names, but a `default` local still is,
    /// and an `esmReexport` elsewhere in the file may name the key.
    pub(super) fn plan_exports(&mut self, call: &CallExpression<'_>, list: &ArrayExpression<'_>, ctx: &Ctx<'_>) {
        let modules = self.export_modules(call, ctx);
        let bindings = esm_bindings(list);
        let names: Vec<&str> = bindings.iter().map(|(name, _)| *name).collect();
        let mangled = has_mangled_keys(&names);
        for (name, binding) in bindings {
            let local = match binding {
                EsmBinding::Value(value) => resolve_expr(value, ctx),
                EsmBinding::Getter(getter) => getter_target(getter).and_then(|id| resolve(id, ctx)),
            };
            let Some(symbol) = local else { continue };
            self.exported_locals.insert(symbol);
            if name == "default" {
                self.defaults.push(DefaultExport {
                    local: symbol,
                    module: modules.first().cloned(),
                });
            } else if !mangled && is_recoverable_export_name(name) {
                self.plan(symbol, name);
            } else if mangled && !modules.is_empty() {
                self.mangled_exports.push((modules.clone(), name.to_string(), symbol));
            }
        }
    }

    /// The module ids a `s` / `S` call declares exports for: its hoisted id
    /// argument, or the ids of the factory whose context it calls.
    pub(super) fn export_modules(&self, call: &CallExpression<'_>, ctx: &Ctx<'_>) -> Vec<String> {
        if let Some(id) = call
            .arguments
            .get(1)
            .and_then(Argument::as_expression)
            .and_then(module_id)
        {
            return vec![id];
        }
        let Expression::StaticMemberExpression(member) = call.callee.without_parentheses() else {
            return Vec::new();
        };
        resolve_expr(&member.object, ctx)
            .and_then(|symbol| self.contexts.get(&symbol).cloned())
            .unwrap_or_default()
    }

    /// `__turbopack_context__.S([id | namespace, "exported,imported,…", 0, …])`
    /// tells the export name behind another module's (possibly mangled) key.
    pub(super) fn record_reexports(&mut self, list: &ArrayExpression<'_>, ctx: &Ctx<'_>) {
        let Some(groups) = reexport_groups(list) else {
            return;
        };
        let exported: Vec<&str> = groups
            .iter()
            .flat_map(|group| group.pairs.iter().map(|(name, _)| name.as_str()))
            .collect();
        if has_mangled_keys(&exported) {
            return;
        }
        for group in &groups {
            let source = match &group.source {
                ReexportSource::Module(id) => Some(id.clone()),
                ReexportSource::Namespace(expr) => {
                    resolve_expr(expr, ctx).and_then(|symbol| self.import_modules.get(&symbol).cloned())
                }
            };
            let Some(source) = source else { continue };
            for (name, key) in &group.pairs {
                if !is_recoverable_export_name(name) {
                    continue;
                }
                self.reexport_names
                    .entry((source.clone(), key.clone()))
                    .and_modify(|known| {
                        if known.as_deref() != Some(name.as_str()) {
                            *known = None;
                        }
                    })
                    .or_insert_with(|| Some(name.clone()));
            }
        }
    }

    /// `x = __turbopack_context__.i(123)` / `.r(123)` → `module_123`, with a
    /// development id `"[project]/src/foo.ts [app-client] (ecmascript)"` →
    /// `module_src_foo_ts` (the id stays in the call); `x = [await]
    /// __turbopack_context__.x("pkg", …)` / `.y("pkg")` → `external_pkg`;
    /// `x = __turbopack_context__.f(__turbopack_context__.r(id))` (a
    /// `require.context` map) → `requireContext_<id>`. Returns the name and
    /// the module id an `.i` / `.r` import loads.
    pub(super) fn import_name(&self, init: &Expression<'_>, ctx: &Ctx<'_>) -> Option<(String, Option<String>)> {
        let init = match init.without_parentheses() {
            Expression::AwaitExpression(expr) => &expr.argument,
            init => init,
        };
        let Expression::CallExpression(call) = init.without_parentheses() else {
            return None;
        };
        let member = self.context_member(&call.callee, ctx)?;
        let arg = call.arguments.first()?.as_expression()?;
        match member {
            "i" | "r" if call.arguments.len() == 1 => {
                let id = module_id(arg)?;
                Some((format!("module_{}", module_ident(&id)), Some(id)))
            }
            "x" | "y" => Some((format!("external_{}", module_ident(&module_id(arg)?)), None)),
            "f" if call.arguments.len() == 1 => {
                let map = match arg.without_parentheses() {
                    Expression::CallExpression(map) if self.context_member(&map.callee, ctx) == Some("r") => {
                        map.arguments.first()?.as_expression().and_then(module_id)
                    }
                    Expression::ObjectExpression(_) => None,
                    _ => return None,
                };
                let name = map.map_or_else(
                    || "requireContext".to_string(),
                    |id| format!("requireContext_{}", module_ident(&id)),
                );
                Some((name, None))
            }
            _ => None,
        }
    }

    pub(super) fn plan_factories(&mut self, registration: Registration<'_, '_>) {
        self.found.registrations += 1;
        if let Payload::Factories(groups) = registration.payload {
            for group in groups {
                self.found.factories += 1;
                let params = factory_params(group.factory).and_then(simple_params);
                if let Some(context) = self.plan_params(params, &FACTORY_PARAMS)
                    && !group.ids.is_empty()
                {
                    self.contexts.insert(context, group.ids);
                }
            }
        }
    }
}
