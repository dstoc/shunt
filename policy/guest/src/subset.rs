//! Shunt routing language v1. Regorus owns parsing and evaluation. This
//! visitor accepts only the supported nodes from its pinned, typed AST.
use regorus::Value;
use regorus::unstable::{Expr, Literal, Module, Rule, RuleHead};

fn named(expr: &Expr, name: &str) -> bool {
    matches!(expr, Expr::Var { value: Value::String(s), .. } if s.as_ref() == name)
}

fn expression(expr: &Expr) -> bool {
    match expr {
        Expr::String { .. }
        | Expr::RawString { .. }
        | Expr::Number { .. }
        | Expr::Bool { .. }
        | Expr::Null { .. } => true,
        Expr::Var { .. } => named(expr, "input"),
        Expr::Array { items, .. } | Expr::Set { items, .. } => {
            items.iter().all(|item| expression(item))
        }
        Expr::Object { fields, .. } => fields
            .iter()
            .all(|(_, k, v)| expression(k) && expression(v)),
        Expr::RefDot { refr, .. } => expression(refr),
        Expr::RefBrack { refr, index, .. } => expression(refr) && expression(index),
        Expr::BoolExpr { lhs, rhs, .. } => expression(lhs) && expression(rhs),
        Expr::Membership {
            key: None,
            value,
            collection,
            ..
        } => expression(value) && expression(collection),
        Expr::Call { fcn, params, .. } => {
            named(fcn, "count") && matches!(params.as_slice(), [arg] if expression(arg))
        }
        _ => false,
    }
}

pub fn accepts(module: &Module) -> bool {
    module.rego_v1
        && named(&module.package.refr, "route")
        && module.imports.is_empty()
        && module.target.is_none()
        && !module.policy.is_empty()
        && module.policy.iter().all(|rule| {
            let Rule::Spec { head, bodies, .. } = rule.as_ref() else {
                return false;
            };
            let valid_head = match head {
                RuleHead::Set {
                    refr,
                    key: Some(key),
                    ..
                } => named(refr, "choices") && expression(key),
                RuleHead::Compr {
                    refr,
                    assign: Some(assign),
                    ..
                } => named(refr, "choices") && expression(&assign.value),
                _ => false,
            };
            valid_head
                && bodies.iter().all(|body| {
                    body.assign
                        .as_ref()
                        .is_none_or(|assign| expression(&assign.value))
                        && body.query.stmts.iter().all(|stmt| {
                            stmt.with_mods.is_empty()
                                && match &stmt.literal {
                                    Literal::Expr { expr, .. } | Literal::NotExpr { expr, .. } => {
                                        expression(expr)
                                    }
                                    _ => false,
                                }
                        })
                })
        })
}
