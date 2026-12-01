//! `sys.argv` lu à la main: un site non énuméré, sauf quand un analyseur le consomme.
//!
//! `parser.parse_args(sys.argv[1:])` donne les arguments à l'analyseur, que le détecteur lit déjà;
//! `sys.argv[0]` est le nom du programme. Tout le reste (`sys.argv[1]`, `len(sys.argv)`, une
//! boucle sur `sys.argv`) lit des arguments sans qu'on puisse les énumérer.

use std::collections::HashSet;

use tree_sitter::Node;

use super::argparse::is_parse_method;
use super::ast::{Args, MAX_DEPTH, method_call};
use super::{Ctx, Value, Var};
use crate::lang::syntax::{line, text};
use crate::obligations::Family;

/// Ce que le détecteur a vu de `sys.argv`.
#[derive(Default)]
pub(super) struct State {
    /// Les lignes des lectures à la main.
    sites: Vec<u32>,
    /// Les variables qui reçoivent `sys.argv`, avec la ligne: un site, sauf si un analyseur les lit.
    pending: Vec<(String, u32)>,
    /// Les noms passés à un analyseur.
    consumed: HashSet<String>,
}

/// Ce qu'une lecture de `sys.argv` devient.
enum Use {
    /// Le nom du programme, ou les arguments donnés à un analyseur.
    Ignored,
    /// Une lecture à la main.
    Site,
    /// Les arguments sont rangés sous ce nom: un site si aucun analyseur ne lit ce nom.
    Named(String),
}

impl<'t> Ctx<'t> {
    /// Une référence à `sys.argv` (ou à `argv` après `from sys import argv`).
    pub(super) fn argv_reference(&mut self, node: Node<'t>) {
        let at = line(node);
        match self.argv_use(node) {
            Use::Ignored => {}
            Use::Site => self.argv.sites.push(at),
            Use::Named(name) => self.argv.pending.push((name, at)),
        }
    }

    fn argv_use(&self, node: Node<'t>) -> Use {
        let mut current = node;
        for _ in 0..MAX_DEPTH {
            let Some(parent) = current.parent() else {
                return Use::Site;
            };
            let is = |field: &str| {
                parent
                    .child_by_field_name(field)
                    .is_some_and(|n| n.id() == current.id())
            };
            match parent.kind() {
                "subscript" if is("value") => {
                    if is_program_name(parent, self.source) {
                        return Use::Ignored;
                    }
                    current = parent;
                }
                "parenthesized_expression" | "boolean_operator" | "conditional_expression" => {
                    current = parent;
                }
                "argument_list" | "keyword_argument" => return self.argv_argument(parent, current),
                "assignment" if is("right") => {
                    return named(parent.child_by_field_name("left"), self);
                }
                "default_parameter" | "typed_default_parameter" if is("value") => {
                    return named(parent.child_by_field_name("name"), self);
                }
                _ => return Use::Site,
            }
        }
        Use::Site
    }

    /// Les arguments passés à un appel: l'analyseur les consomme, une fonction du fichier les
    /// range sous le nom de son paramètre, tout autre appel les lit à sa façon.
    fn argv_argument(&self, parent: Node<'t>, current: Node<'t>) -> Use {
        let (list, keyword) = if parent.kind() == "keyword_argument" {
            let Some(list) = parent.parent() else {
                return Use::Site;
            };
            (list, parent.child_by_field_name("name"))
        } else {
            (parent, None)
        };
        let Some(call) = list.parent().filter(|c| c.kind() == "call") else {
            return Use::Site;
        };
        if self.parser_call(call) {
            return Use::Ignored;
        }
        let Some(function) = call.child_by_field_name("function") else {
            return Use::Site;
        };
        let Some(definition) = self.functions.get(text(function, self.source)) else {
            return Use::Site;
        };
        let names = super::ast::parameter_names(*definition, self.source);
        let name = match keyword {
            Some(k) => Some(text(k, self.source).to_string()),
            None => Args::read(call, self.source)
                .positional
                .iter()
                .position(|n| n.id() == current.id())
                .and_then(|i| names.get(i).cloned()),
        };
        name.map_or(Use::Site, Use::Named)
    }

    /// L'appel donne ses arguments à un analyseur: `x.parse_args(...)`, `cli.main(args=...)` ou
    /// l'appel d'une commande click ou d'une application typer.
    fn parser_call(&self, call: Node<'t>) -> bool {
        if let Some((_, method)) = method_call(call, self.source)
            && is_parse_method(&method)
        {
            return true;
        }
        call.child_by_field_name("function").is_some_and(|f| {
            matches!(
                self.value_of(f),
                Value::Known(Var::Click(_) | Var::Typer(_))
            ) || method_call(call, self.source).is_some_and(|(r, m)| {
                m == "main" && matches!(self.value_of(r), Value::Known(Var::Click(_)))
            })
        })
    }

    /// Un appel d'analyseur: les noms qu'il reçoit ne sont plus des lectures à la main.
    pub(super) fn argv_parse_call(&mut self, call: Node<'t>) {
        if !self.parser_call(call) {
            return;
        }
        let args = Args::read(call, self.source);
        let given = args
            .positional
            .iter()
            .copied()
            .chain(args.keywords.iter().map(|(_, v)| *v));
        let mut names = Vec::new();
        for node in given {
            let mut node = node;
            while matches!(node.kind(), "subscript" | "parenthesized_expression") {
                let Some(inner) = node
                    .child_by_field_name("value")
                    .or_else(|| node.named_child(0))
                else {
                    break;
                };
                node = inner;
            }
            if node.kind() == "identifier" {
                names.push(text(node, self.source).to_string());
            }
        }
        self.argv.consumed.extend(names);
    }

    /// La première ligne où `sys.argv` est lu à la main, une fois les noms consommés retirés.
    pub(super) fn argv_finish(&mut self) {
        let state = std::mem::take(&mut self.argv);
        let pending = state
            .pending
            .iter()
            .filter(|(name, _)| !state.consumed.contains(name))
            .map(|(_, at)| *at);
        let first = state.sites.iter().copied().chain(pending).min();
        if let Some(at) = first {
            self.unresolved(Family::Flag, at, "sys.argv is read directly");
            self.unresolved(Family::Command, at, "sys.argv is read directly");
        }
    }
}

fn named<'t>(target: Option<Node<'t>>, ctx: &Ctx<'t>) -> Use {
    match target {
        Some(t) if t.kind() == "identifier" => Use::Named(ctx.text(t).to_string()),
        _ => Use::Site,
    }
}

/// `sys.argv[0]`: le nom du programme, pas un argument.
fn is_program_name(subscript: Node, source: &str) -> bool {
    subscript
        .child_by_field_name("subscript")
        .is_some_and(|i| i.kind() == "integer" && text(i, source) == "0")
}
