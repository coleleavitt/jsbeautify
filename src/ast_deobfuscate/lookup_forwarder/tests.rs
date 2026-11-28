use super::*;
use crate::ast_deobfuscate::test_support::{assert_same_name_in_another_scope_is_untouched, run_collect_inline};

fn run(code: &str) -> String {
    run_collect_inline(
        code,
        LookupForwarderCollector::new(),
        LookupForwarderCollector::forwarders,
        LookupForwarderInliner::new,
    )
}

#[test]
fn inlines_fn_declaration_forwarder() {
    let out = run("function bI(x) { return x19()[x]; } var r = bI(5);");
    assert!(out.contains("x19()[5]"), "got: {out}");
    assert!(!out.contains("function bI"), "forwarder must be removed: {out}");
}

#[test]
fn inlines_var_forwarder() {
    let out = run("var bI = function(x) { return x19()[x]; }; var r = bI(y);");
    assert!(out.contains("x19()[y]"), "got: {out}");
    assert!(!out.contains("var bI"), "declaration must be removed: {out}");
}

#[test]
fn leaves_multi_arg_alone() {
    let out = run("function f(x, y) { return x19()[x]; } f(1, 2);");
    assert!(out.contains("function f"), "two-arg fn must be kept: {out}");
}

#[test]
fn leaves_non_member_return_alone() {
    let out = run("function f(x) { return x + 1; } f(5);");
    assert!(out.contains("function f"), "must keep: {out}");
}

#[test]
fn leaves_accessor_with_args_alone() {
    let out = run("function f(x) { return acc(1)[x]; } f(5);");
    assert!(out.contains("function f"), "must keep (accessor takes args): {out}");
}

#[test]
fn does_not_remove_same_name_var_with_different_shape() {
    // Inner function Xt is a lookup forwarder; outer var Xt is a 2-arg operator proxy.
    // The inliner must NOT remove the outer var Xt declaration.
    let code = r"
            var Xt = function(a, b) { return a + b; };
            (function Ql() {
                function Xt(x) { return Tl()[x]; }
                var r = Xt(5);
            })();
            var z = Xt(1, 2);
        ";
    let out = run(code);
    assert!(
        out.contains("var Xt"),
        "outer var Xt (operator proxy) must be preserved: {out}"
    );
}

#[test]
fn forwarder_used_as_a_value_is_kept() {
    let out = run("function bI(x) { return x19()[x]; }\nvar r = [1].map(bI);\nvar s = bI(5);");
    assert!(out.contains("function bI") && out.contains("bI(5)"), "got: {out}");
}

#[test]
fn accessor_shadowed_at_the_call_site_is_kept() {
    let out = run("function bI(x) { return x19()[x]; }\nfunction f(x19) { return bI(5); }");
    assert!(out.contains("function bI") && out.contains("bI(5)"), "got: {out}");
}

#[test]
fn same_name_in_another_scope_is_untouched() {
    assert_same_name_in_another_scope_is_untouched(
        run,
        "function f() { function bI(x) { return x19()[x]; } return bI(1); }\nfunction g(bI) { return bI(2); }",
        "x19()[1]",
        "return bI(2)",
    );
}
