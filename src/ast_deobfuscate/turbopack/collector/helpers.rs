use oxc_ast::ast::{
    AssignmentOperator, AssignmentTarget, Class, ClassElement, ConditionalExpression, Expression, Function,
    ObjectExpression, ObjectPropertyKind, PropertyKey, Statement,
};
use oxc_syntax::identifier::is_identifier_name;
use oxc_syntax::keyword::is_reserved_keyword_or_global_object;
use oxc_syntax::operator::{BinaryOperator, UnaryOperator};
use oxc_syntax::symbol::SymbolId;

use crate::ast_deobfuscate::webpack::shapes::{resolve_expr, simple_params};

use super::Ctx;

pub(super) fn object_property<'b, 'a>(object: &'b ObjectExpression<'a>, name: &str) -> Option<&'b Expression<'a>> {
    object.properties.iter().find_map(|prop| match prop {
        ObjectPropertyKind::ObjectProperty(p) if p.key.is_specific_static_name(name) => Some(&p.value),
        _ => None,
    })
}

/// The function of `name(…) {…}` / `name: function (…) {…}` in `object`.
pub(super) fn object_method<'b, 'a>(object: &'b ObjectExpression<'a>, name: &str) -> Option<&'b Function<'a>> {
    match object_property(object, name)?.without_parentheses() {
        Expression::FunctionExpression(func) => Some(func),
        _ => None,
    }
}

/// What the worker entrypoint's `abort` is called with.
pub(super) const WORKER_ABORT_MESSAGES: [&str; 2] = [
    "Worker entrypoint must be loaded in a worker context",
    "Missing worker bootstrap config",
];

/// `(n) => typeof params[n] === "string" ? params[n] : ""`: the worker
/// entrypoint's `param`; returns `params`.
pub(super) fn worker_param_source(init: &Expression<'_>, ctx: &Ctx<'_>) -> Option<SymbolId> {
    let Expression::ArrowFunctionExpression(arrow) = init.without_parentheses() else {
        return None;
    };
    let params = simple_params(&arrow.params)?;
    let [param] = params.as_slice() else {
        return None;
    };
    let Some(Expression::ConditionalExpression(cond)) = arrow.body.as_expression().map(Expression::without_parentheses)
    else {
        return None;
    };
    let ConditionalExpression {
        test,
        consequent,
        alternate,
        ..
    } = &**cond;
    let indexed = |expr: &Expression<'_>| match expr.without_parentheses() {
        Expression::ComputedMemberExpression(m) if resolve_expr(&m.expression, ctx) == Some(*param) => {
            resolve_expr(&m.object, ctx)
        }
        _ => None,
    };
    let typeof_indexed = |expr: &Expression<'_>| match expr.without_parentheses() {
        Expression::UnaryExpression(u) if u.operator == UnaryOperator::Typeof => indexed(&u.argument),
        _ => None,
    };
    let is_string = |expr: &Expression<'_>, value: &str| matches!(expr.without_parentheses(), Expression::StringLiteral(s) if s.value == value);
    let Expression::BinaryExpression(test) = test.without_parentheses() else {
        return None;
    };
    let checked = if is_string(&test.right, "string") {
        typeof_indexed(&test.left)
    } else if is_string(&test.left, "string") {
        typeof_indexed(&test.right)
    } else {
        None
    };
    let source = indexed(consequent)?;
    (matches!(test.operator, BinaryOperator::StrictEquality | BinaryOperator::Equality)
        && is_string(alternate, "")
        && checked == Some(source))
    .then_some(source)
}

/// The `CHUNK_BASE_PATH` fallback of
/// `typeof TURBOPACK_CHUNK_BASE_PATH === "string" ? TURBOPACK_CHUNK_BASE_PATH : CHUNK_BASE_PATH`
/// (`browser/runtime/base/runtime-base.ts`).
pub(super) fn chunk_base_path_fallback<'b, 'a>(init: &'b Expression<'a>) -> Option<&'b Expression<'a>> {
    let Expression::ConditionalExpression(cond) = init.without_parentheses() else {
        return None;
    };
    let reads_global = matches!(cond.consequent.without_parentheses(), Expression::Identifier(id) if id.name == "TURBOPACK_CHUNK_BASE_PATH");
    let tests_global = matches!(cond.test.without_parentheses(), Expression::BinaryExpression(test)
        if [&test.left, &test.right].iter().any(|side| matches!(side.without_parentheses(),
            Expression::UnaryExpression(u) if u.operator == UnaryOperator::Typeof
                && matches!(&u.argument, Expression::Identifier(id) if id.name == "TURBOPACK_CHUNK_BASE_PATH"))));
    (reads_global && tests_global).then_some(&cond.alternate)
}

/// Production builds may replace export names with the shortest keys that fit
/// them all (`turbopack-ecmascript/src/references/esm/mangle/table.rs`): one
/// character for up to 54 exports, two for up to 3510. Such keys are not names.
pub(super) fn has_mangled_keys(names: &[&str]) -> bool {
    let width = match names.len() {
        1..=54 => 1,
        55..=3510 => 2,
        _ => return false,
    };
    names.iter().all(|name| name.len() <= width)
}

/// Export names worth giving to a local: legal binding names other than `default`.
pub(super) fn is_recoverable_export_name(name: &str) -> bool {
    name != "default"
        && is_identifier_name(name)
        && !is_reserved_keyword_or_global_object(name)
        && !matches!(name, "arguments" | "eval")
}

/// `this.<prop> = <param>` resolving to `param`.
pub(super) fn this_assignment<'b>(expr: &'b Expression<'_>, ctx: &Ctx<'_>) -> Option<(&'b str, SymbolId)> {
    let Expression::AssignmentExpression(assign) = expr else {
        return None;
    };
    let AssignmentTarget::StaticMemberExpression(member) = &assign.left else {
        return None;
    };
    if assign.operator != AssignmentOperator::Assign || !matches!(member.object, Expression::ThisExpression(_)) {
        return None;
    }
    Some((member.property.name.as_str(), resolve_expr(&assign.right, ctx)?))
}

/// `function Context(module, exports) { this.m = module; this.e = exports }`.
pub(super) fn is_context_constructor(func: &Function<'_>, ctx: &Ctx<'_>) -> bool {
    let params = simple_params(&func.params);
    let (Some(body), Some([module, exports])) = (func.body.as_ref(), params.as_deref()) else {
        return false;
    };
    let mut assignments = Vec::new();
    for statement in &body.statements {
        let Statement::ExpressionStatement(stmt) = statement else {
            return false;
        };
        match &stmt.expression {
            Expression::SequenceExpression(seq) => assignments.extend(seq.expressions.iter()),
            expr => assignments.push(expr),
        }
    }
    let assigned: Option<Vec<_>> = assignments.into_iter().map(|e| this_assignment(e, ctx)).collect();
    matches!(assigned.as_deref(), Some([("m", m), ("e", e)]) if m == module && e == exports)
}

/// `class X extends Error { name = "UpdateApplyError"; … }`: the name the
/// class gives its errors.
pub(super) fn error_class_name<'b>(class: &'b Class<'_>) -> Option<&'b str> {
    if !matches!(class.heritage.as_ref().map(|h| &h.expression), Some(Expression::Identifier(id)) if id.name == "Error")
    {
        return None;
    }
    class.body.body.iter().find_map(|element| match element {
        ClassElement::PropertyDefinition(prop)
            if !prop.r#static && matches!(&prop.key, PropertyKey::StaticIdentifier(key) if key.name == "name") =>
        {
            match prop.value.as_ref()?.without_parentheses() {
                Expression::StringLiteral(name) => name.value.as_str().filter(|name| is_identifier_name(name)),
                _ => None,
            }
        }
        _ => None,
    })
}
