//! Ce que le fichier lie une fois pour toutes, lu avant la visite: les constantes de texte
//! (`const API_PREFIX = "/api/v1"`), les noms de fonctions et de classes, et les méthodes de
//! routage détachées de leur objet (`const get = app.get.bind(app)`, `const { get } = app`).
//!
//! Lu d'avance, car une fonction écrite plus haut que la constante s'en sert aussi. Un nom lié
//! plusieurs fois n'est jamais résolu ici: l'appelant vérifie `Bindings::is_ambiguous`.

use std::collections::{HashMap, HashSet};

use oxc_ast::ast::{
    BinaryOperator, BindingPattern, Class, Expression, Function, Program, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};

use super::MAX_DEPTH;
use super::syntax::{as_call, as_member, ident, key_name, member_name, method, text};

/// Une méthode d'un objet détachée de lui: `get` dans `const get = app.get.bind(app)`.
#[derive(Clone, Debug)]
pub(super) struct Detached {
    /// Le nom de la méthode (`get`, `post`, `route`...).
    pub method: String,
    /// La variable dont elle vient (`app`), si c'est un simple nom.
    pub object: Option<String>,
    /// Les arguments liés d'avance par `bind` après `this`: au plus le chemin. `Some(None)`: un
    /// argument lié qui n'est pas un littéral.
    pub bound_path: Option<Option<String>>,
}

#[derive(Default)]
pub(super) struct Constants {
    /// `const NOM = "texte"` (`Some`), ou un texte calculé (`None`: gabarit à expressions,
    /// concaténation, `let`/`var` initialisé par un texte, qui peut changer).
    strings: HashMap<String, Option<String>>,
    /// Les fonctions et les classes déclarées (`function f`, `class C`, `const f = () => {}`).
    functions: HashSet<String>,
    /// Les méthodes détachées, par nom de variable.
    detached: HashMap<String, Detached>,
    /// Les débuts des appels `x.m.bind(...)` qui initialisent une variable lue ici.
    bind_spans: HashSet<u32>,
    /// `const doc = app.route("/doc")`: le chemin (`None` s'il n'est pas un littéral) dont les
    /// verbes appelés sur la variable déclarent la route.
    route_vars: HashMap<String, Option<String>>,
}

impl Constants {
    pub(super) fn read(program: &Program<'_>) -> Self {
        let mut reader = Self::default();
        reader.visit_program(program);
        reader
    }

    /// Le texte d'une constante: `Some(Some(t))` littéral, `Some(None)` calculé, `None` si le
    /// nom ne porte pas de texte connu.
    pub(super) fn string(&self, name: &str) -> Option<Option<&str>> {
        self.strings.get(name).map(Option::as_deref)
    }

    pub(super) fn is_function(&self, name: &str) -> bool {
        self.functions.contains(name)
    }

    pub(super) fn detached(&self, name: &str) -> Option<&Detached> {
        self.detached.get(name)
    }

    /// L'appel `bind` qui commence à `start` initialise-t-il une variable suivie?
    pub(super) fn is_tracked_bind(&self, start: u32) -> bool {
        self.bind_spans.contains(&start)
    }

    /// Le chemin d'une variable qui porte `app.route(chemin)`: `Some(None)` s'il est calculé.
    pub(super) fn route_var(&self, name: &str) -> Option<Option<&str>> {
        self.route_vars.get(name).map(Option::as_deref)
    }

    fn declare(
        &mut self,
        kind: VariableDeclarationKind,
        pattern: &BindingPattern<'_>,
        init: &Expression<'_>,
    ) {
        match pattern {
            BindingPattern::BindingIdentifier(id) => {
                let name = id.name.as_str().to_string();
                let inner = init.get_inner_expression();
                if matches!(
                    inner,
                    Expression::ArrowFunctionExpression(_)
                        | Expression::FunctionExpression(_)
                        | Expression::ClassExpression(_)
                ) {
                    self.functions.insert(name.clone());
                }
                if let Some(value) = text_value(init) {
                    let fixed = kind == VariableDeclarationKind::Const;
                    self.strings.insert(name.clone(), value.filter(|_| fixed));
                }
                if let Some(path) = super::routes::chain_route_arg(init) {
                    let path = path.as_expression().and_then(text);
                    self.route_vars.insert(name.clone(), path);
                }
                if let Some(detached) = self.detach(init) {
                    self.detached.insert(name, detached);
                }
            }
            // `const { get, post: p } = app`: chaque méthode prise sur l'objet.
            BindingPattern::ObjectPattern(object) => {
                let Some(source) = ident(init) else { return };
                for p in &object.properties {
                    if let (Some(key), Some(local)) =
                        (key_name(&p.key), p.value.get_identifier_name())
                    {
                        self.detached.insert(
                            local.as_str().to_string(),
                            Detached {
                                method: key,
                                object: Some(source.to_string()),
                                bound_path: None,
                            },
                        );
                    }
                }
            }
            _ => {}
        }
    }

    /// `app.get.bind(app, ...)` ou `app.get` seul.
    fn detach(&mut self, init: &Expression<'_>) -> Option<Detached> {
        if let Some(call) = as_call(init) {
            if method(call).as_deref() != Some("bind") {
                return None;
            }
            let target = as_member(&call.callee)?.object();
            let member = as_member(target)?;
            self.bind_spans.insert(call.span.start);
            let bound_path = call
                .arguments
                .get(1)
                .map(|a| a.as_expression().and_then(text));
            return Some(Detached {
                method: member_name(member)?,
                object: ident(member.object()).map(str::to_string),
                bound_path,
            });
        }
        let member = as_member(init)?;
        Some(Detached {
            method: member_name(member)?,
            object: Some(ident(member.object())?.to_string()),
            bound_path: None,
        })
    }
}

/// Un texte: `Some(Some(t))` littéral, `Some(None)` gabarit à expressions ou concaténation.
fn text_value(expr: &Expression<'_>) -> Option<Option<String>> {
    if let Some(t) = text(expr) {
        return Some(Some(t));
    }
    is_text(expr, 0).then_some(None)
}

/// L'expression rend-elle un texte (gabarit, ou concaténation dont un côté est un texte)? Au-delà
/// de la borne de profondeur, on répond oui: un texte calculé est un site, jamais un silence.
fn is_text(expr: &Expression<'_>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return true;
    }
    match expr.get_inner_expression() {
        Expression::StringLiteral(_) | Expression::TemplateLiteral(_) => true,
        Expression::BinaryExpression(b) if b.operator == BinaryOperator::Addition => {
            is_text(&b.left, depth + 1) || is_text(&b.right, depth + 1)
        }
        _ => false,
    }
}

impl<'a> Visit<'a> for Constants {
    fn visit_variable_declaration(&mut self, it: &VariableDeclaration<'a>) {
        for d in &it.declarations {
            if let Some(init) = &d.init {
                self.declare(it.kind, &d.id, init);
            }
        }
        walk::walk_variable_declaration(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: oxc_syntax::scope::ScopeFlags) {
        if let Some(id) = &it.id {
            self.functions.insert(id.name.as_str().to_string());
        }
        walk::walk_function(self, it, flags);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        if let Some(id) = &it.id {
            self.functions.insert(id.name.as_str().to_string());
        }
        walk::walk_class(self, it);
    }
}
