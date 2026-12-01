//! Petits utilitaires de lecture de l'arbre: littéraux, appels, membres et objets.

use oxc_ast::ast::{
    Argument, ArrayExpression, CallExpression, ChainElement, Expression, MemberExpression,
    ObjectExpression, ObjectPropertyKind, PropertyKey,
};
use oxc_span::Span;

/// Les débuts de ligne d'un fichier, pour convertir une position en numéro de ligne.
pub(super) struct Lines(Vec<u32>);

impl Lines {
    pub(super) fn new(source: &str) -> Self {
        Self(
            std::iter::once(0)
                .chain(
                    source
                        .match_indices('\n')
                        .map(|(i, _)| u32::try_from(i + 1).unwrap_or(u32::MAX)),
                )
                .collect(),
        )
    }

    /// La ligne (à partir de 1) où commence `span`.
    pub(super) fn of(&self, span: Span) -> u32 {
        u32::try_from(self.0.partition_point(|&s| s <= span.start)).unwrap_or(u32::MAX)
    }
}

/// La valeur d'un littéral texte: chaîne, ou gabarit sans expression.
pub(super) fn text(expr: &Expression<'_>) -> Option<String> {
    match expr.get_inner_expression() {
        Expression::StringLiteral(s) => s.value.as_str().map(str::to_string),
        Expression::TemplateLiteral(t) if t.expressions.is_empty() => {
            t.single_quasi()?.as_str().map(str::to_string)
        }
        _ => None,
    }
}

pub(super) fn arg_text(arg: &Argument<'_>) -> Option<String> {
    arg.as_expression().and_then(text)
}

/// Un texte, ou un tableau de textes; `None` dès qu'un élément n'est pas un littéral.
pub(super) fn texts(expr: &Expression<'_>) -> Option<Vec<String>> {
    match expr.get_inner_expression() {
        Expression::ArrayExpression(array) => array_texts(array),
        other => text(other).map(|t| vec![t]),
    }
}

pub(super) fn array_texts(array: &ArrayExpression<'_>) -> Option<Vec<String>> {
    array
        .elements
        .iter()
        .map(|e| e.as_expression().and_then(text))
        .collect()
}

/// L'appel que l'expression est (à travers parenthèses, types et `?.`).
pub(super) fn as_call<'e, 'a>(expr: &'e Expression<'a>) -> Option<&'e CallExpression<'a>> {
    match expr.get_inner_expression() {
        Expression::CallExpression(call) => Some(&**call),
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::CallExpression(call) => Some(&**call),
            _ => None,
        },
        _ => None,
    }
}

/// L'accès à un membre que l'expression est (à travers parenthèses, types et `?.`).
pub(super) fn as_member<'e, 'a>(expr: &'e Expression<'a>) -> Option<&'e MemberExpression<'a>> {
    match expr.get_inner_expression() {
        Expression::ChainExpression(chain) => chain.expression.as_member_expression(),
        other => other.as_member_expression(),
    }
}

/// Le nom de la méthode appelée: `option` dans `a.option(...)`.
pub(super) fn method(call: &CallExpression<'_>) -> Option<String> {
    member_name(as_member(&call.callee)?)
}

pub(super) fn member_name(member: &MemberExpression<'_>) -> Option<String> {
    member.static_property_name()?.as_str().map(str::to_string)
}

/// Ce sur quoi la méthode est appelée: `a` dans `a.option(...)`.
pub(super) fn receiver<'e, 'a>(call: &'e CallExpression<'a>) -> Option<&'e Expression<'a>> {
    Some(as_member(&call.callee)?.object())
}

/// L'endroit où écrire la ligne d'un appel de méthode: le nom de la méthode, pas le début de la
/// chaîne (une chaîne s'étend sur plusieurs lignes).
pub(super) fn method_span(call: &CallExpression<'_>) -> Span {
    as_member(&call.callee)
        .and_then(MemberExpression::static_property_info)
        .map_or(call.span, |(span, _)| span)
}

pub(super) fn ident<'a>(expr: &Expression<'a>) -> Option<&'a str> {
    match expr.get_inner_expression() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

/// Le nom de la fonction appelée directement: `parseArgs` dans `parseArgs(...)`.
pub(super) fn callee_ident_name<'a>(call: &CallExpression<'a>) -> Option<&'a str> {
    ident(&call.callee)
}

/// Le nom du dernier segment d'une référence: `app` pour `app` ou `this.app`.
pub(super) fn last_name(expr: &Expression<'_>) -> Option<String> {
    match ident(expr) {
        Some(name) => Some(name.to_string()),
        None => member_name(as_member(expr)?),
    }
}

pub(super) fn key_name(key: &PropertyKey<'_>) -> Option<String> {
    key.static_name()
        .and_then(|n| n.as_str().map(str::to_string))
}

/// La valeur de la propriété `name` d'un objet littéral.
pub(super) fn prop<'e, 'a>(
    obj: &'e ObjectExpression<'a>,
    name: &str,
) -> Option<&'e Expression<'a>> {
    obj.properties.iter().find_map(|p| match p {
        ObjectPropertyKind::ObjectProperty(p) if key_name(&p.key).as_deref() == Some(name) => {
            Some(&p.value)
        }
        _ => None,
    })
}

pub(super) fn is_function(expr: &Expression<'_>) -> bool {
    matches!(
        expr.get_inner_expression(),
        Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
    )
}

pub(super) fn object_of<'e, 'a>(expr: &'e Expression<'a>) -> Option<&'e ObjectExpression<'a>> {
    match expr.get_inner_expression() {
        Expression::ObjectExpression(obj) => Some(&**obj),
        _ => None,
    }
}

pub(super) fn arg_object<'e, 'a>(arg: &'e Argument<'a>) -> Option<&'e ObjectExpression<'a>> {
    arg.as_expression().and_then(object_of)
}
