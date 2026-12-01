//! Les bibliothèques qu'un `import` ne suffit pas à compromettre: un framework web sans
//! détecteur et une bibliothèque d'environnement ne comptent que lorsqu'on s'en sert.
//!
//! `decouple.config("PORT")` et `env.int("PORT")` (environs) nomment leur variable: ce sont des
//! lectures. Tout autre usage d'une bibliothèque d'environnement, ou d'un framework sans détecteur,
//! est un site non énuméré, une fois par bibliothèque, à la première ligne qui s'en sert.

use std::collections::HashSet;

use tree_sitter::Node;

use super::ast::{Args, head, key, last, literal_string, method_call};
use super::{Ctx, ENV_HELPERS, OTHER_SERVERS};
use crate::lang::syntax::{line, named_children};
use crate::obligations::Family;

const NOT_LITERAL: &str = "environment variable name is not a string literal";

/// Les lecteurs typés d'`environs`: `env.int("PORT")`.
const ENVIRONS_READERS: &[&str] = &[
    "str",
    "int",
    "bool",
    "float",
    "decimal",
    "list",
    "dict",
    "json",
    "datetime",
    "date",
    "time",
    "timedelta",
    "url",
    "uuid",
    "path",
    "log_level",
    "enum",
];

#[derive(Default)]
pub(super) struct State {
    /// Les bibliothèques déjà signalées.
    reported: HashSet<String>,
    /// Les variables qui portent un `environs.Env()`.
    environs: HashSet<String>,
}

impl<'t> Ctx<'t> {
    /// Une référence dont le nom qualifié part d'une bibliothèque de la liste.
    pub(super) fn library_reference(&mut self, node: Node<'t>, qualified: &str) {
        // Le nom du module seul (`decouple` dans `decouple.config`): c'est l'attribut qui compte.
        if !qualified.contains('.') {
            return;
        }
        let package = head(qualified);
        if OTHER_SERVERS.contains(&package) {
            let reason = format!("requests are handled by {package}, which has no detector");
            self.library_site(package, Family::Route, line(node), reason);
        } else if ENV_HELPERS.contains(&package) && !self.named_reader(node, qualified) {
            let reason = format!(
                "environment variables are read through {package}; they are not enumerated"
            );
            self.library_site(package, Family::Env, line(node), reason);
        }
    }

    fn library_site(&mut self, package: &str, family: Family, at: u32, reason: String) {
        if self.libs.reported.insert(package.to_string()) {
            self.unresolved(family, at, reason);
        }
    }

    /// La référence est une lecture qui nomme sa variable, ou le constructeur d'`environs` rangé
    /// dans une variable: `library_call` et `library_assign` s'en occupent.
    fn named_reader(&self, node: Node<'t>, qualified: &str) -> bool {
        match (head(qualified), last(qualified)) {
            ("decouple", "config" | "Csv" | "Choices" | "undefined") => {
                last(qualified) != "config" || is_called(node)
            }
            ("environs", "Env") => self.environs_target(node).is_some() || is_called(node),
            ("environs", "EnvError" | "ValidationError") => true,
            _ => false,
        }
    }

    /// `x = Env()` ou `self.env = Env()`: la clé de la variable.
    fn environs_target(&self, node: Node<'t>) -> Option<String> {
        let call = node.parent().filter(|c| c.kind() == "call")?;
        let assignment = call.parent().filter(|a| a.kind() == "assignment")?;
        key(assignment.child_by_field_name("left")?, self.source)
    }

    /// `x = environs.Env()`: la variable porte le lecteur.
    pub(super) fn library_assign(&mut self, assignment: Node<'t>) {
        let Some(call) = assignment
            .child_by_field_name("right")
            .filter(|c| c.kind() == "call")
        else {
            return;
        };
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        if self.qualify(function).as_deref() == Some("environs.Env")
            && let Some(target) = assignment
                .child_by_field_name("left")
                .and_then(|l| key(l, self.source))
        {
            self.libs.environs.insert(target);
        }
    }

    /// `config("NAME")` de decouple et `env.int("NAME")` d'environs.
    pub(super) fn library_call(&mut self, call: Node<'t>) {
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        if self.qualify(function).as_deref() == Some("decouple.config") {
            let args = Args::read(call, self.source);
            self.library_read(&args, "option", "decouple", line(call), "");
            return;
        }
        let Some((receiver, method)) = method_call(call, self.source) else {
            return;
        };
        if !self.is_environs(receiver) {
            return;
        }
        if ENVIRONS_READERS.contains(&method.as_str()) {
            let args = Args::read(call, self.source);
            match self.environs_prefix(call) {
                Some(prefix) => {
                    self.library_read(&args, "name", "environs", line(call), &prefix);
                }
                None => {
                    self.recognise(Family::Env, "environs");
                    self.unresolved(
                        Family::Env,
                        line(call),
                        "environs reads this variable under a prefix that is not a string literal; it is not enumerated",
                    );
                }
            }
        } else if method == "prefixed" {
            // Un préfixe littéral ouvert par `with` est ajouté aux noms lus dessous; tout autre
            // usage cache les noms qu'il produit.
            let literal = Args::read(call, self.source)
                .get(0, "prefix")
                .and_then(|p| literal_string(p, self.source))
                .is_some();
            if !(literal && with_item(call)) {
                self.unresolved(
                    Family::Env,
                    line(call),
                    "environs reads its variables under a prefix; they are not enumerated",
                );
            }
        }
    }

    /// Le receveur est un `environs.Env()` suivi, ou l'appel du constructeur lui-même.
    fn is_environs(&self, receiver: Node<'t>) -> bool {
        key(receiver, self.source).is_some_and(|k| self.libs.environs.contains(&k))
            || receiver.kind() == "call"
                && receiver
                    .child_by_field_name("function")
                    .and_then(|f| self.qualify(f))
                    .is_some_and(|q| q == "environs.Env")
    }

    /// Le préfixe que les `with env.prefixed("P_"):` englobants ajoutent au nom lu, du plus
    /// extérieur au plus intérieur; `None` quand l'un d'eux n'est pas un littéral.
    fn environs_prefix(&self, call: Node<'t>) -> Option<String> {
        let mut parts = Vec::new();
        let mut node = call;
        while let Some(parent) = node.parent() {
            node = parent;
            if parent.kind() != "with_statement" {
                continue;
            }
            // Le corps est l'enfant `body`: un appel dans les `with_item` eux-mêmes n'est pas
            // dessous.
            if !parent.child_by_field_name("body").is_some_and(|b| {
                b.start_byte() <= call.start_byte() && call.end_byte() <= b.end_byte()
            }) {
                continue;
            }
            let items: Vec<Node<'t>> = named_children(parent)
                .into_iter()
                .filter(|c| c.kind() == "with_clause")
                .flat_map(named_children)
                .filter(|i| i.kind() == "with_item")
                .collect();
            for item in items.into_iter().rev() {
                let Some(mut value) = item.child_by_field_name("value") else {
                    continue;
                };
                if value.kind() == "as_pattern" {
                    let Some(first) = named_children(value).into_iter().next() else {
                        continue;
                    };
                    value = first;
                }
                let Some((receiver, method)) = method_call(value, self.source) else {
                    continue;
                };
                if method != "prefixed" || !self.is_environs(receiver) {
                    continue;
                }
                let prefix = Args::read(value, self.source)
                    .get(0, "prefix")
                    .and_then(|p| literal_string(p, self.source))?;
                parts.push(prefix);
            }
        }
        parts.reverse();
        Some(parts.concat())
    }

    fn library_read(
        &mut self,
        args: &Args<'t>,
        keyword: &str,
        library: &str,
        at: u32,
        prefix: &str,
    ) {
        self.recognise(Family::Env, library);
        match args
            .get(0, keyword)
            .and_then(|k| literal_string(k, self.source))
        {
            Some(name) => {
                let detail = args
                    .keyword("default")
                    .or_else(|| args.get(1, "default"))
                    .map(|d| format!("default {}", super::clip(self.text(d))));
                self.found(Family::Env, format!("{prefix}{name}"), at, None, detail);
            }
            None => self.unresolved(Family::Env, at, NOT_LITERAL),
        }
    }
}

/// L'appel est la valeur d'un `with` (`with env.prefixed("P_"):` ou `... as p:`).
fn with_item(call: Node) -> bool {
    let parent = call.parent();
    let parent = match parent {
        Some(p) if p.kind() == "as_pattern" => p.parent(),
        other => other,
    };
    parent.is_some_and(|p| p.kind() == "with_item")
}

/// La référence est le `function` d'un appel.
fn is_called(node: Node) -> bool {
    node.parent().is_some_and(|p| {
        p.kind() == "call"
            && p.child_by_field_name("function")
                .is_some_and(|f| f.id() == node.id())
    })
}
