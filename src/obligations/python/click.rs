//! `click`: groupes, commandes et options, résolus à la fin du fichier parce qu'un groupe peut
//! recevoir ses commandes par `add_command` après coup.

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

use super::ast::{Args, head, key, last, literal_string, literal_strings, method_call};
use super::{Ctx, FlagDecl, Value, Var, flag_names, positional_name};
use crate::lang::syntax::{line, named_children};
use crate::obligations::Family;

/// Une commande ou un groupe click défini par une fonction décorée.
pub(super) struct Object {
    key: String,
    group: bool,
    name: String,
    detail: Option<String>,
    line: u32,
    /// La clé du groupe qui la contient, quand on la connaît.
    parent: Option<String>,
    flags: Vec<FlagDecl>,
}

/// Une commande ajoutée à un groupe par `add_command` avec un nom littéral.
struct Added {
    parent: String,
    name: String,
    line: u32,
}

#[derive(Default)]
pub(super) struct State {
    objects: Vec<Object>,
    added: Vec<Added>,
    add_command_seen: bool,
    /// Les commandes appelées dans le fichier, hors de toute fonction: `hello()`, `hello.main()`.
    called: HashSet<usize>,
}

/// Les paquets qui offrent l'interface de click sous un autre nom.
const CLICK_PACKAGES: &[&str] = &["click", "rich_click", "asyncclick"];

/// `help_option_names` d'un groupe vaut aussi pour ses sous-commandes, où on ne le liste pas.
const GROUP_HELP: &str = "help_option_names of a group also name the help options of its subcommands; they are not listed there";

/// Les clés de `context_settings` (`click.Context`) sans effet sur les options acceptées ni sur
/// leurs noms: `obj` (un objet du programme), `default_map` (des valeurs par défaut),
/// `terminal_width`, `max_content_width`, `color` et `show_default` (la mise en forme de
/// l'aide), `resilient_parsing` (taire les erreurs pendant la complétion) et
/// `allow_interspersed_args` (l'ordre des arguments, pas leurs noms).
const CONTEXT_INERT: &[&str] = &[
    "obj",
    "default_map",
    "terminal_width",
    "max_content_width",
    "color",
    "show_default",
    "resilient_parsing",
    "allow_interspersed_args",
];

/// Les suffixes que click 8.2 retire du nom d'une commande tiré d'un nom de fonction.
const TRIMMED_SUFFIXES: &[&str] = &["_command", "_cmd", "_group", "_grp"];

impl<'t> Ctx<'t> {
    /// La fonction `definition` est peut-être une commande click.
    pub(super) fn click_decorated(&mut self, definition: Node<'t>, decorators: &[Node<'t>]) {
        if definition.kind() != "function_definition" {
            return;
        }
        let mut declaration = None;
        let mut flags = Vec::new();
        let mut custom = Vec::new();
        let mut foreign = None;
        for decorator in decorators {
            let Some(expression) = named_children(*decorator)
                .into_iter()
                .find(|n| n.kind() != "comment")
            else {
                continue;
            };
            let call = (expression.kind() == "call").then_some(expression);
            let target = call
                .and_then(|c| c.child_by_field_name("function"))
                .unwrap_or(expression);
            match self.click_role(target) {
                Role::Declares { group, parent } => declaration = Some((group, parent, call)),
                Role::Option(kind) => {
                    flags.extend(self.click_option(&kind, call, line(expression)))
                }
                Role::Argument => flags.extend(self.click_argument(call, line(expression))),
                Role::Neutral => {}
                Role::Custom => custom.push((self.text(target).to_string(), line(expression))),
                Role::Foreign(name) => foreign = Some((name, line(expression))),
                Role::Other => {}
            }
        }
        let Some((group, parent, call)) = declaration else {
            if let Some((name, at)) = foreign {
                let reason = format!(
                    "a command is declared on {name}, which comes from another module; it is not followed"
                );
                self.unresolved(Family::Command, at, reason.clone());
                self.unresolved(Family::Flag, at, reason);
            }
            return;
        };
        self.click_declare(definition, group, parent, call, flags);
        for (name, at) in custom {
            let reason = format!("decorator {name} may add options that are not enumerated");
            self.unresolved(Family::Flag, at, reason);
            if group {
                let reason = format!("decorator {name} may add commands that are not enumerated");
                self.unresolved(Family::Command, at, reason);
            }
        }
    }

    /// Le rôle d'un décorateur pour une fonction qui est une commande click.
    fn click_role(&self, target: Node<'t>) -> Role {
        let qualified = self.qualify(target);
        if let Some(q) = qualified.as_deref()
            && CLICK_PACKAGES.contains(&head(q))
        {
            return match last(q) {
                "command" => Role::Declares {
                    group: false,
                    parent: None,
                },
                "group" => Role::Declares {
                    group: true,
                    parent: None,
                },
                "option"
                | "version_option"
                | "password_option"
                | "confirmation_option"
                | "help_option" => Role::Option(last(q).to_string()),
                "argument" => Role::Argument,
                // Les décorateurs qui passent le contexte ou un objet, et la mise en forme de
                // l'aide de rich-click: rien sur la ligne de commande.
                name if name.starts_with("pass_")
                    || matches!(name, "make_pass_decorator" | "rich_config") =>
                {
                    Role::Neutral
                }
                // Tout autre décorateur de click peut ajouter des options: un site.
                _ => Role::Custom,
            };
        }
        if let Some((receiver, method)) = method_call_of(target, self.source)
            && matches!(method.as_str(), "command" | "group" | "callback")
        {
            if method != "callback" {
                let role = self.click_member(receiver, method == "group");
                if !matches!(role, Role::Other) {
                    return role;
                }
            }
            // Ni click ni typer dans le fichier, sur un objet importé: une commande qu'on ne
            // sait pas lire.
            if !self.click_imported() && !self.imports.has("typer") && self.is_received(receiver) {
                return Role::Foreign(self.text(receiver).to_string());
            }
            if method == "callback" {
                return Role::Other;
            }
        }
        if last(self.text(target)).starts_with("pass_") {
            return Role::Neutral;
        }
        match qualified.as_deref().map(head) {
            Some("functools" | "flask" | "asyncio") => Role::Neutral,
            Some(_) => Role::Custom,
            None if target.kind() == "identifier" => Role::Custom,
            None => Role::Other,
        }
    }

    /// `@receveur.command()` est une commande click quand le receveur en est un groupe, ou qu'il
    /// vient d'ailleurs dans un fichier qui importe click.
    fn click_member(&self, receiver: Node<'t>, group: bool) -> Role {
        match self.value_of(receiver) {
            Value::Known(Var::Click(index)) => Role::Declares {
                group,
                parent: Some(self.click.objects[index].key.clone()),
            },
            Value::Unknown | Value::Param
                if self.click_imported() && !self.imports.has("typer") =>
            {
                let parent = key(receiver, self.source).unwrap_or_default();
                Role::Declares {
                    group,
                    parent: Some(parent),
                }
            }
            _ => Role::Other,
        }
    }

    fn click_declare(
        &mut self,
        function: Node<'t>,
        group: bool,
        parent: Option<String>,
        call: Option<Node<'t>>,
        mut flags: Vec<FlagDecl>,
    ) {
        let Some(function_name) = function.child_by_field_name("name") else {
            return;
        };
        let function_name = self.text(function_name).to_string();
        let args = call.map(|c| Args::read(c, self.source)).unwrap_or_default();
        let at = line(function);
        let help = self.click_settings(&args, at);
        if group && !help.is_empty() {
            self.unresolved(Family::Flag, at, GROUP_HELP);
        }
        flags.extend(help);
        let (name, detail) = match args.get(0, "name") {
            Some(node) => match literal_string(node, self.source) {
                Some(name) => (name, None),
                None => {
                    self.unresolved(Family::Command, at, "command name is not a string literal");
                    derived(&function_name)
                }
            },
            None => derived(&function_name),
        };
        self.recognise(Family::Command, "click");
        self.recognise(Family::Flag, "click");
        let index = self.click.objects.len();
        self.click.objects.push(Object {
            key: function_name.clone(),
            group,
            name,
            detail,
            line: at,
            parent,
            flags,
        });
        let tracked = function
            .child_by_field_name("name")
            .and_then(|n| self.var_key(n))
            .unwrap_or(function_name);
        self.set_var(tracked, Var::Click(index));
    }

    /// `context_settings` et `cls=`: ce qu'ils changent aux options de la commande.
    ///
    /// - `ignore_unknown_options`, `allow_extra_args`: des arguments non déclarés passent, un
    ///   site;
    /// - `auto_envvar_prefix`: chaque option lit une variable, un site sur `env`;
    /// - `help_option_names`: les options d'aide, rendues nommées quand c'est une liste de
    ///   littéraux;
    /// - `token_normalize_func`: les options sont reconnues sous d'autres graphies, un site;
    /// - les clés de `CONTEXT_INERT`, sans effet sur les noms;
    /// - toute autre clé, une clé ou une valeur non littérale: un site.
    ///
    /// `cls=` d'une classe qui n'est pas de click peut ajouter ou renommer commandes et options.
    pub(super) fn click_settings(&mut self, args: &Args<'t>, at: u32) -> Vec<FlagDecl> {
        let mut help = Vec::new();
        if let Some(settings) = args.keyword("context_settings") {
            help = self.context_settings(settings, at);
        }
        if let Some(cls) = args.keyword("cls")
            && !self
                .qualify(cls)
                .is_some_and(|q| CLICK_PACKAGES.contains(&head(&q)) || head(&q) == "typer")
        {
            let reason = format!(
                "command class {} may add or rename commands and options",
                self.text(cls)
            );
            self.unresolved(Family::Command, at, reason.clone());
            self.unresolved(Family::Flag, at, reason);
        }
        help
    }

    /// Les entrées de `context_settings`: un dictionnaire, `dict(...)`, ou un nom affecté une
    /// fois au niveau du module à l'un des deux.
    fn context_settings(&mut self, settings: Node<'t>, at: u32) -> Vec<FlagDecl> {
        let settings = if settings.kind() == "identifier" {
            self.module_assignment(self.text(settings))
                .filter(|v| matches!(v.kind(), "dictionary" | "call"))
                .unwrap_or(settings)
        } else {
            settings
        };
        let mut entries: Vec<(String, Node<'t>)> = Vec::new();
        let mut opaque = false;
        match settings.kind() {
            "dictionary" => {
                for pair in named_children(settings) {
                    match pair.kind() {
                        "pair" => match (
                            pair.child_by_field_name("key")
                                .and_then(|k| literal_string(k, self.source)),
                            pair.child_by_field_name("value"),
                        ) {
                            (Some(k), Some(v)) => entries.push((k, v)),
                            _ => opaque = true,
                        },
                        "comment" => {}
                        _ => opaque = true,
                    }
                }
            }
            "call"
                if settings
                    .child_by_field_name("function")
                    .is_some_and(|f| self.text(f) == "dict") =>
            {
                let inner = Args::read(settings, self.source);
                opaque = inner.splat || !inner.positional.is_empty();
                entries.extend(inner.keywords.iter().map(|(k, v)| (k.clone(), *v)));
            }
            _ => opaque = true,
        }
        if opaque {
            self.unresolved(
                Family::Flag,
                at,
                "context_settings may accept arguments the command does not declare",
            );
        }
        let mut help = Vec::new();
        for (key, value) in entries {
            let off = matches!(self.text(value), "False" | "None");
            match key.as_str() {
                "ignore_unknown_options" | "allow_extra_args" => {
                    if self.text(value) != "False" {
                        self.unresolved(
                            Family::Flag,
                            at,
                            "context_settings may accept arguments the command does not declare",
                        );
                    }
                }
                "auto_envvar_prefix" => {
                    if self.text(value) != "None" {
                        self.unresolved(Family::Env, at, super::AUTO_ENVVAR);
                    }
                }
                "help_option_names" => match literal_strings(value, self.source) {
                    Some(names) => {
                        let names: Vec<String> =
                            names.into_iter().filter(|n| n.starts_with('-')).collect();
                        help.extend(flag_names(&names).map(|(name, detail)| FlagDecl {
                            name,
                            detail: detail.or_else(|| Some("help option".to_string())),
                            line: at,
                        }));
                    }
                    None => self.unresolved(
                        Family::Flag,
                        at,
                        "help_option_names is not a list of string literals",
                    ),
                },
                "token_normalize_func" if !off => self.unresolved(
                    Family::Flag,
                    at,
                    "token_normalize_func changes how options are matched; the spellings accepted are not enumerated",
                ),
                "token_normalize_func" => {}
                k if CONTEXT_INERT.contains(&k) => {}
                k => self.unresolved(
                    Family::Flag,
                    at,
                    format!(
                        "context_settings key {k} is not followed; it may change the options the command accepts"
                    ),
                ),
            }
        }
        help
    }

    /// Les drapeaux d'un `@click.option(...)` ou d'un des décorateurs d'option tout faits de
    /// click: `version_option` (`--version`; son premier argument positionnel est la version),
    /// `password_option` (`--password`), `confirmation_option` (`--yes`) et `help_option`
    /// (`--help`), sous les noms passés en argument quand il y en a.
    fn click_option(&mut self, kind: &str, call: Option<Node<'t>>, at: u32) -> Vec<FlagDecl> {
        let args = call.map(|c| Args::read(c, self.source)).unwrap_or_default();
        self.click_envvars(&args, at);
        let skip = usize::from(kind == "version_option");
        let literals: Vec<Option<String>> = args
            .positional
            .iter()
            .skip(skip)
            .map(|n| literal_string(*n, self.source))
            .collect();
        let given = literals.len();
        if args.splat || literals.iter().any(Option::is_none) {
            self.unresolved(Family::Flag, at, "option names are not string literals");
        }
        let mut spellings: Vec<String> = literals
            .into_iter()
            .flatten()
            .flat_map(|s| {
                s.split('/')
                    .map(|p| p.trim().to_string())
                    .collect::<Vec<_>>()
            })
            .filter(|s| s.starts_with('-'))
            .collect();
        let default = match kind {
            "version_option" => Some("--version"),
            "password_option" => Some("--password"),
            "confirmation_option" => Some("--yes"),
            "help_option" => Some("--help"),
            _ => None,
        };
        if given == 0
            && !args.splat
            && let Some(default) = default
        {
            spellings.push(default.to_string());
        }
        flag_names(&spellings)
            .map(|(name, detail)| FlagDecl {
                name,
                detail,
                line: at,
            })
            .into_iter()
            .collect()
    }

    /// `@click.argument("name")`: un paramètre positionnel, nommé comme dans le code.
    fn click_argument(&mut self, call: Option<Node<'t>>, at: u32) -> Vec<FlagDecl> {
        let args = call.map(|c| Args::read(c, self.source)).unwrap_or_default();
        self.click_envvars(&args, at);
        let name = args
            .get(0, "name")
            .and_then(|n| literal_string(n, self.source));
        // `required=False` ou une valeur par défaut rendent l'argument facultatif; `nargs=-1`
        // (ou plus d'une valeur) en fait une liste.
        let optional = args
            .keyword("required")
            .is_some_and(|n| self.text(n) == "False")
            || args.keyword("default").is_some();
        let variadic = args
            .keyword("nargs")
            .and_then(|n| self.text(n).trim().parse::<i64>().ok())
            .is_some_and(|n| !(0..=1).contains(&n));
        match name {
            Some(name) if !args.splat => vec![FlagDecl {
                name: positional_name(&name, optional, variadic),
                detail: Some("positional".to_string()),
                line: at,
            }],
            _ => {
                self.unresolved(Family::Flag, at, "argument name is not a string literal");
                Vec::new()
            }
        }
    }

    /// `envvar="NAME"` ou `envvar=["A", "B"]`: l'option lit ces variables.
    pub(super) fn click_envvars(&mut self, args: &Args<'t>, at: u32) {
        let Some(node) = args.keyword("envvar") else {
            return;
        };
        match literal_strings(node, self.source) {
            Some(names) => {
                for name in names {
                    self.found(
                        Family::Env,
                        name,
                        at,
                        None,
                        Some("option envvar".to_string()),
                    );
                }
            }
            None => self.unresolved(
                Family::Env,
                at,
                "environment variable name is not a string literal",
            ),
        }
    }

    pub(super) fn click_call(&mut self, call: Node<'t>) {
        self.click_called(call);
        if let Some(q) = call
            .child_by_field_name("function")
            .and_then(|f| self.qualify(f))
            && CLICK_PACKAGES.contains(&head(&q))
        {
            match last(&q) {
                "Command" | "Group" | "MultiCommand" | "CommandCollection" => self.unresolved(
                    Family::Command,
                    line(call),
                    "click command is built by a constructor, not a decorator",
                ),
                "Option" => self.unresolved(
                    Family::Flag,
                    line(call),
                    "click option is built by a constructor, not a decorator",
                ),
                _ => {}
            }
        }
        if let Some((receiver, method)) = method_call(call, self.source)
            && method == "add_command"
            && (self.click_imported()
                || matches!(self.value_of(receiver), Value::Known(Var::Click(_))))
        {
            self.click_add_command(call, receiver);
        }
    }

    /// `hello()`, `hello(args=...)` ou `hello.main(...)` au chargement du module (hors de toute
    /// fonction, ou dans une fonction que le module appelle): la commande est le programme.
    fn click_called(&mut self, call: Node<'t>) {
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        let target = match method_call(call, self.source) {
            Some((receiver, method)) if method == "main" => receiver,
            _ => function,
        };
        if let Value::Known(Var::Click(index)) = self.value_of(target)
            && self.runs_at_load(call)
        {
            self.click.called.insert(index);
        }
    }

    fn click_add_command(&mut self, call: Node<'t>, receiver: Node<'t>) {
        self.click.add_command_seen = true;
        let args = Args::read(call, self.source);
        let at = line(call);
        let parent = key(receiver, self.source).unwrap_or_default();
        let name = args
            .get(1, "name")
            .and_then(|n| literal_string(n, self.source));
        let target = match args.positional.first().map(|n| self.value_of(*n)) {
            Some(Value::Known(Var::Click(index))) => Some(index),
            _ => None,
        };
        match (target, name) {
            (Some(index), name) => {
                let object = &mut self.click.objects[index];
                object.parent = Some(parent);
                if let Some(name) = name {
                    object.name = name;
                    object.detail = None;
                }
            }
            (None, Some(name)) => self.click.added.push(Added {
                parent,
                name,
                line: at,
            }),
            (None, None) => self.unresolved(
                Family::Command,
                at,
                "command added with add_command is not defined in this file",
            ),
        }
    }

    /// Range les commandes et les options. Un groupe racine donne des options globales. Une
    /// commande sans groupe dans le fichier n'est jamais une Command: appelée dans le fichier, elle
    /// est le programme et ses options n'ont pas de portée; sinon son rattachement est ailleurs
    /// (`add_command` d'un autre fichier, point d'entrée) et ses options portent son nom.
    pub(super) fn click_finish(&mut self) {
        let state = std::mem::take(&mut self.click);
        let by_key: HashMap<&str, usize> = state
            .objects
            .iter()
            .enumerate()
            .map(|(i, o)| (o.key.as_str(), i))
            .collect();
        let is_root = |i: usize| state.objects[i].parent.is_none() && state.objects[i].group;
        let is_loose = |i: usize| state.objects[i].parent.is_none() && !state.objects[i].group;
        let path = |start: usize| {
            let mut names = Vec::new();
            let mut current = start;
            while !is_root(current) && names.len() < 32 {
                names.push(state.objects[current].name.as_str());
                let parent = state.objects[current]
                    .parent
                    .as_deref()
                    .and_then(|p| by_key.get(p));
                match parent {
                    Some(&next) => current = next,
                    None => break,
                }
            }
            names.reverse();
            names.join(" ")
        };
        let mut foreign: Vec<(&str, u32)> = Vec::new();
        for (index, object) in state.objects.iter().enumerate() {
            let parent = object.parent.as_deref();
            if let Some(parent) = parent.filter(|p| !by_key.contains_key(p))
                && !foreign.iter().any(|(p, _)| *p == parent)
            {
                foreign.push((parent, object.line));
            }
            if parent.is_none() && !state.called.contains(&index) {
                let reason = if object.group {
                    format!(
                        "click group {} is declared here but run or mounted elsewhere; its commands are named from it",
                        object.name
                    )
                } else {
                    format!(
                        "click command {} is declared here but attached or run elsewhere",
                        object.name
                    )
                };
                self.unresolved(Family::Command, object.line, reason.clone());
                self.unresolved(Family::Flag, object.line, reason);
            }
            let path = path(index);
            let scope = if is_loose(index) && state.called.contains(&index) {
                None
            } else {
                (!path.is_empty()).then(|| path.clone())
            };
            if !is_root(index) && !is_loose(index) {
                let detail = object.detail.clone();
                self.found(Family::Command, path, object.line, None, detail);
            }
            for flag in &object.flags {
                let flag = flag.clone();
                self.found(
                    Family::Flag,
                    flag.name,
                    flag.line,
                    scope.clone(),
                    flag.detail,
                );
            }
        }
        for (parent, at) in foreign {
            let reason = format!(
                "click group {parent} is not created in this file; the place of the commands added to it is not known here"
            );
            self.unresolved(Family::Command, at, reason.clone());
            self.unresolved(Family::Flag, at, reason);
        }
        for added in &state.added {
            let parent = by_key
                .get(added.parent.as_str())
                .map(|&i| path(i))
                .unwrap_or_default();
            let name = if parent.is_empty() {
                added.name.clone()
            } else {
                format!("{parent} {}", added.name)
            };
            self.found(Family::Command, name, added.line, None, None);
        }
    }
}

enum Role {
    Declares {
        group: bool,
        parent: Option<String>,
    },
    Option(String),
    /// `@click.argument("nom")`: un paramètre positionnel.
    Argument,
    Neutral,
    /// Un décorateur qui n'est pas de click et peut ajouter des options.
    Custom,
    /// `@objet.command()` sur un objet importé, sans click ni typer dans le fichier.
    Foreign(String),
    Other,
}

/// `receveur.methode` d'un décorateur sans appel: le receveur et la méthode.
fn method_call_of<'t>(target: Node<'t>, source: &str) -> Option<(Node<'t>, String)> {
    if target.kind() != "attribute" {
        return None;
    }
    let method = crate::lang::syntax::text(target.child_by_field_name("attribute")?, source);
    Some((target.child_by_field_name("object")?, method.to_string()))
}

/// Le nom que click tire d'un nom de fonction: minuscules, `_` devient `-`.
fn derived(function: &str) -> (String, Option<String>) {
    let name = function.to_lowercase().replace('_', "-");
    let trimmed = TRIMMED_SUFFIXES
        .iter()
        .any(|s| function.to_lowercase().ends_with(s));
    let detail = trimmed.then(|| "click 8.2 and later drop this name's suffix".to_string());
    (name, detail)
}

impl<'t> Ctx<'t> {
    /// Une classe qui étend une commande ou un groupe de click (ou de Typer): `get_command`,
    /// `list_commands` ou `parse_args` y fournissent des commandes et des options qu'on ne lit pas.
    pub(super) fn click_class(&mut self, class: Node<'t>) {
        let Some(bases) = class.child_by_field_name("superclasses") else {
            return;
        };
        for base in named_children(bases) {
            let Some(q) = self.qualify(base) else {
                continue;
            };
            let click = CLICK_PACKAGES.contains(&head(&q))
                && matches!(
                    last(&q),
                    "Command" | "Group" | "MultiCommand" | "CommandCollection" | "BaseCommand"
                );
            let typer = head(&q) == "typer" && matches!(last(&q), "TyperGroup" | "TyperCommand");
            if click || typer {
                let name = class
                    .child_by_field_name("name")
                    .map_or("", |n| self.text(n));
                let reason = format!(
                    "class {name} extends {q}; the commands and options it supplies are not enumerated"
                );
                self.unresolved(Family::Command, line(class), reason.clone());
                self.unresolved(Family::Flag, line(class), reason);
                return;
            }
        }
    }

    /// Le fichier importe click ou un paquet qui en reprend l'interface.
    pub(super) fn click_imported(&self) -> bool {
        CLICK_PACKAGES.iter().any(|m| self.imports.has(m))
    }
}
