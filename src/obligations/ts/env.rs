//! Variables d'environnement: `process.env`, `Bun.env`, `import.meta.env`, `Deno.env.get`.
//!
//! Un accès au nom littéral est une obligation. Un accès au nom calculé, ou l'objet entier
//! (étalé, parcouru, passé en argument), est un site non énuméré. Deux usages ne lisent rien et
//! restent hors du compte: l'écriture (`process.env.X = ...`) et la transmission telle quelle à un
//! processus lancé (`spawn(cmd, { env: process.env })` de `child_process`, `execa`, `cross-spawn`,
//! `new Worker(f, { env })`). Toute autre fonction qui reçoit `{ env: process.env }`, et toute
//! propriété à qui on l'affecte (`this.env = process.env`), peut le lire: c'est un site.

use oxc_ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, AssignmentTargetMaybeDefault,
    AssignmentTargetProperty, BinaryExpression, BindingPattern, CallExpression,
    ComputedMemberExpression, Expression, IdentifierReference, MemberExpression,
    ObjectAssignmentTarget, ObjectPropertyKind, StaticMemberExpression, UnaryExpression,
    UnaryOperator, VariableDeclarator,
};
use std::collections::HashSet;

use oxc_ast::ast::{Argument, Program};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};

use super::imports::package_of;
use super::syntax::{
    arg_text, as_call, as_member, ident, key_name, member_name, method, object_of, prop, text,
};
use super::{Collector, MAX_DEPTH};
use crate::obligations::Family;

/// Les méthodes de `Object.prototype`: `process.env.hasOwnProperty(...)` n'est pas la variable
/// `hasOwnProperty` mais un usage de l'objet entier.
const OBJECT_METHODS: &[&str] = &[
    "hasOwnProperty",
    "isPrototypeOf",
    "propertyIsEnumerable",
    "toLocaleString",
    "toString",
    "valueOf",
    "constructor",
];

/// Les constantes que Vite définit dans `import.meta.env`: ce ne sont pas des variables
/// d'environnement.
const VITE_CONSTANTS: &[&str] = &["DEV", "PROD", "MODE", "BASE_URL", "SSR"];

const AMBIGUOUS_ALIAS: &str =
    "environment alias is bound more than once in the file, so what it reads cannot be told";
const WHOLE_ENV: &str = "the whole environment object is used (spread, iterated, copied or passed on), so the variable names cannot be listed";
const COMPUTED_NAME: &str = "environment variable name is not a string literal";

/// `env(c)` de `hono/adapter`: l'appel rend l'environnement du runtime (variables de Node, de
/// Bun, de Deno, ou liaisons de Cloudflare), lu comme `process.env`.
fn is_hono_env_call(expr: &Expression<'_>, names: &HashSet<String>) -> bool {
    as_call(expr.get_inner_expression())
        .and_then(|c| ident(&c.callee))
        .is_some_and(|callee| names.contains(callee))
}

/// `process`, `globalThis.process`, `global.process`, `require("process")`,
/// `await import("process")` (et son `.default`), ou un nom lié au module `process` (import ou
/// alias `const p = process`, `const p = await import("node:process")`).
fn is_process(expr: &Expression<'_>, names: &HashSet<String>) -> bool {
    is_process_at(expr, names, 0)
}

fn is_process_at(expr: &Expression<'_>, names: &HashSet<String>, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    if ident(expr).is_some_and(|n| n == "process" || names.contains(n)) {
        return true;
    }
    if as_call(expr)
        .and_then(|c| c.common_js_require())
        .is_some_and(|s| package_of(&s.value.display().to_string()) == "process")
    {
        return true;
    }
    if let Expression::AwaitExpression(awaited) = expr.get_inner_expression() {
        return is_process_import(&awaited.argument);
    }
    as_member(expr).is_some_and(|m| match member_name(m).as_deref() {
        Some("process") => matches!(ident(m.object()), Some("globalThis" | "global")),
        // L'espace de noms d'un import dynamique porte `process` sous `default`.
        Some("default") => is_process_at(m.object(), names, depth + 1),
        _ => false,
    })
}

/// `import("process")` ou `import("node:process")`.
pub(super) fn is_process_import(expr: &Expression<'_>) -> bool {
    match expr.get_inner_expression() {
        Expression::ImportExpression(import) => {
            text(&import.source).is_some_and(|s| package_of(&s) == "process")
        }
        _ => false,
    }
}

/// Ce dont on lit `.env`: `process`, `Bun` ou `import.meta`.
fn has_env_property(expr: &Expression<'_>, names: &HashSet<String>) -> bool {
    is_process(expr, names)
        || ident(expr) == Some("Bun")
        || matches!(expr.get_inner_expression(), Expression::ImportMeta(_))
}

fn is_env_member(member: &MemberExpression<'_>, names: &HashSet<String>) -> bool {
    member_name(member).as_deref() == Some("env") && has_env_property(member.object(), names)
}

/// `import.meta.env`, ou un alias qui en vient.
fn is_vite_env(expr: &Expression<'_>, aliases: &HashSet<String>) -> bool {
    match ident(expr) {
        Some(name) => aliases.contains(name),
        None => as_member(expr).is_some_and(|m| {
            member_name(m).as_deref() == Some("env")
                && matches!(m.object().get_inner_expression(), Expression::ImportMeta(_))
        }),
    }
}

/// Les alias de l'environnement du fichier, lus avant la visite: une fonction écrite plus haut
/// que `const env = process.env` s'en sert aussi.
struct AliasReader {
    /// Les noms qui désignent `process`: imports du module, puis alias (`const p = process`).
    names: HashSet<String>,
    aliases: HashSet<String>,
    vite: HashSet<String>,
    /// Les noms locaux de `env` importé de `hono/adapter`.
    hono_env: HashSet<String>,
}

impl AliasReader {
    fn is_env(&self, expr: &Expression<'_>) -> bool {
        match ident(expr) {
            Some(name) => self.aliases.contains(name),
            None => {
                as_member(expr).is_some_and(|m| is_env_member(m, &self.names))
                    || is_hono_env_call(expr, &self.hono_env)
            }
        }
    }

    fn bind(&mut self, name: &str, value: &Expression<'_>) {
        if is_process(value, &self.names) {
            self.names.insert(name.to_string());
        }
        if self.is_env(value) {
            self.aliases.insert(name.to_string());
            if is_vite_env(value, &self.vite) {
                self.vite.insert(name.to_string());
            }
        }
    }
}

impl<'a> Visit<'a> for AliasReader {
    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let Some(init) = &it.init {
            match &it.id {
                BindingPattern::BindingIdentifier(id) => self.bind(id.name.as_str(), init),
                BindingPattern::ObjectPattern(object) if has_env_property(init, &self.names) => {
                    for p in &object.properties {
                        let Some(name) = p.value.get_identifier_name() else {
                            continue;
                        };
                        match key_name(&p.key).as_deref() {
                            Some("env") => {
                                self.aliases.insert(name.as_str().to_string());
                                if matches!(init.get_inner_expression(), Expression::ImportMeta(_))
                                {
                                    self.vite.insert(name.as_str().to_string());
                                }
                            }
                            // `const { default: proc } = await import("process")`.
                            Some("default") if is_process(init, &self.names) => {
                                self.names.insert(name.as_str().to_string());
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let (AssignmentOperator::Assign, AssignmentTarget::AssignmentTargetIdentifier(id)) =
            (it.operator, &it.left)
        {
            self.bind(id.name.as_str(), &it.right);
        }
        walk::walk_assignment_expression(self, it);
    }
}

fn target_member<'e, 'a>(target: &'e AssignmentTarget<'a>) -> Option<&'e MemberExpression<'a>> {
    target.as_member_expression()
}

/// Les fonctions de `child_process` qui lancent un processus avec l'option `env`.
const CHILD_PROCESS_LAUNCHERS: &[&str] = &[
    "spawn",
    "spawnSync",
    "exec",
    "execSync",
    "execFile",
    "execFileSync",
    "fork",
];

/// Les paquets dont toute fonction lance un processus (`execa`, `execaSync`, `$`, `execaNode`,
/// `execaCommand`...; `spawn` et `spawn.sync` de `cross-spawn`).
const LAUNCHER_PACKAGES: &[&str] = &["execa", "cross-spawn"];

const PROCESS_LEAK: &str = "the process object is passed on, exported or taken apart, so the environment variables and arguments read through it cannot be listed";

/// La valeur par défaut littérale d'un nom déstructuré: `C = "x"`.
fn default_of(pattern: &BindingPattern<'_>) -> Option<String> {
    match pattern {
        BindingPattern::AssignmentPattern(a) => text(&a.right).map(|v| format!("default {v:?}")),
        _ => None,
    }
}

impl Collector {
    /// Lit d'avance les alias de l'environnement (déclarations, imports de `process`).
    pub(super) fn seed_env_aliases(&mut self, program: &Program<'_>) {
        for local in self.imports.locals(&["process"]) {
            if local.imported.as_deref() == Some("env") {
                self.env_aliases.insert(local.name.clone());
            }
        }
        // `import { env } from "hono/adapter"` (le paquet est normalisé en `hono`); un nom lié
        // plusieurs fois peut désigner autre chose.
        self.hono_env = self
            .imports
            .locals(&["hono"])
            .filter(|l| l.imported.as_deref() == Some("env"))
            .map(|l| l.name.clone())
            .filter(|name| !self.bindings.is_ambiguous(name))
            .collect();
        let mut reader = AliasReader {
            names: self.process_names.clone(),
            aliases: self.env_aliases.clone(),
            vite: HashSet::new(),
            hono_env: self.hono_env.clone(),
        };
        // Un alias d'un alias peut être déclaré avant celui-ci: on relit jusqu'à ce que rien ne
        // change.
        for _ in 0..4 {
            let before = reader.aliases.len() + reader.vite.len() + reader.names.len();
            reader.visit_program(program);
            if reader.aliases.len() + reader.vite.len() + reader.names.len() == before {
                break;
            }
        }
        self.env_aliases = reader.aliases;
        self.vite_aliases = reader.vite;
        self.process_names = reader.names;
    }

    /// `process`, `globalThis.process` ou un nom lié au module.
    pub(super) fn is_process(&self, expr: &Expression<'_>) -> bool {
        is_process(expr, &self.process_names)
    }

    fn has_env_property(&self, expr: &Expression<'_>) -> bool {
        has_env_property(expr, &self.process_names)
    }

    /// L'expression désigne-t-elle tout l'environnement (ou un alias de lui)?
    pub(super) fn is_env_object(&self, expr: &Expression<'_>) -> bool {
        match ident(expr) {
            Some(name) => self.env_aliases.contains(name),
            None => {
                as_member(expr).is_some_and(|m| is_env_member(m, &self.process_names))
                    || is_hono_env_call(expr, &self.hono_env)
            }
        }
    }

    /// `env(c)` de hono que rien n'a lu par nom (`env(c).X`, `const { X } = env(c)` et
    /// `const e = env(c)` sont lus avant d'atteindre l'appel): l'objet part entier.
    pub(super) fn hono_env_call<'a>(&mut self, it: &CallExpression<'a>) -> bool {
        if !ident(&it.callee).is_some_and(|callee| self.hono_env.contains(callee)) {
            return false;
        }
        self.env_whole(it.span);
        for arg in &it.arguments {
            self.visit_argument(arg);
        }
        true
    }

    /// `c.env` dans un fichier hono: les liaisons du runtime (Cloudflare Workers), qu'on ne
    /// liste pas; un site par fichier.
    fn hono_bindings(&mut self, object: &Expression<'_>, span: Span) {
        if self.hono_bindings_seen || !self.libs.has_framework("hono") {
            return;
        }
        let Some(name) = ident(object).filter(|n| self.bindings.is_param(n)) else {
            return;
        };
        self.hono_bindings_seen = true;
        let reason =
            format!("the handler reads runtime bindings through {name}.env; they are not listed");
        self.unresolved(Family::Env, span, &reason);
    }

    /// Un nom lu sur `object` (l'environnement), sauf une constante de Vite.
    fn env_read(
        &mut self,
        object: &Expression<'_>,
        name: String,
        span: Span,
        detail: Option<String>,
    ) {
        // Un alias lié plusieurs fois peut désigner autre chose selon l'endroit.
        if ident(object).is_some_and(|n| self.bindings.is_ambiguous(n)) {
            self.unresolved(Family::Env, span, AMBIGUOUS_ALIAS);
            return;
        }
        let vite = is_vite_env(object, &self.vite_aliases);
        if !(vite && VITE_CONSTANTS.contains(&name.as_str())) {
            self.env_found(name, span, detail);
        }
    }

    fn env_found(&mut self, name: String, span: Span, detail: Option<String>) {
        if OBJECT_METHODS.contains(&name.as_str()) {
            self.env_whole(span);
        } else {
            self.add(Family::Env, name, span, None, detail);
        }
    }

    /// L'objet entier est utilisé à `span`, sauf s'il est transmis à un processus enfant.
    fn env_whole(&mut self, span: Span) {
        if !self.forwarded.contains(&span.start) {
            self.unresolved(Family::Env, span, WHOLE_ENV);
        }
    }

    /// `process.env.NAME`.
    pub(super) fn static_member(&mut self, it: &StaticMemberExpression<'_>) -> bool {
        let property = it.property.name.as_str();
        self.require_chain_use(&it.object, it.span);
        if self.is_env_object(&it.object) {
            self.env_read(&it.object, property.to_string(), it.span, None);
            return true;
        }
        // `Deno.env` ailleurs que devant `.get(...)`, `.has(...)`, `.toObject()` (lus par
        // `deno_env_call`): l'objet part sans qu'on voie ce qu'on y lit.
        if property == "env"
            && (self.has_env_property(&it.object) || ident(&it.object) == Some("Deno"))
        {
            self.env_whole(it.span);
            return true;
        }
        if property == "env" {
            self.hono_bindings(&it.object, it.span);
        }
        self.parser_args_read(&it.object, property, it.span);
        self.argv_member(&it.object, property, it.span);
        false
    }

    /// `process.env["NAME"]` et `process.env[name]`; ce dernier ne peut pas être énuméré.
    pub(super) fn computed_member<'a>(&mut self, it: &ComputedMemberExpression<'a>) -> bool {
        let key = it.static_property_name();
        let key = key.as_ref().and_then(|k| k.as_str());
        if self.is_env_object(&it.object) {
            match key {
                Some(name) => self.env_read(&it.object, name.to_string(), it.span, None),
                None => self.unresolved(Family::Env, it.span, COMPUTED_NAME),
            }
            self.visit_expression(&it.expression);
            return true;
        }
        if key == Some("env") && self.has_env_property(&it.object) {
            self.env_whole(it.span);
            return true;
        }
        if key == Some("env") {
            self.hono_bindings(&it.object, it.span);
        }
        self.allow_argv_index(&it.object, &it.expression);
        if let Some(property) = key {
            self.argv_member(&it.object, property, it.span);
        }
        false
    }

    /// Un alias de l'environnement lu ailleurs que comme objet d'un accès.
    pub(super) fn env_alias_use(&mut self, id: &IdentifierReference<'_>) {
        if self.env_aliases.contains(id.name.as_str()) {
            self.env_whole(id.span);
        }
    }

    /// `"NAME" in process.env`.
    pub(super) fn env_in_operator<'a>(&mut self, it: &BinaryExpression<'a>) -> bool {
        if !it.operator.is_in() || !self.is_env_object(&it.right) {
            return false;
        }
        match text(&it.left) {
            Some(name) => self.env_read(&it.right, name, it.span, None),
            None => self.unresolved(Family::Env, it.span, COMPUTED_NAME),
        }
        self.visit_expression(&it.left);
        true
    }

    /// `delete process.env.NAME` est une écriture.
    pub(super) fn env_delete<'a>(&mut self, it: &UnaryExpression<'a>) -> bool {
        if it.operator != UnaryOperator::Delete {
            return false;
        }
        let Some(member) = as_member(&it.argument) else {
            return false;
        };
        if !self.is_env_object(member.object()) {
            return false;
        }
        if let MemberExpression::ComputedMemberExpression(c) = member {
            self.visit_expression(&c.expression);
        }
        true
    }

    /// `Deno.env.get("NAME")`, `.has("NAME")` et `.toObject()`.
    pub(super) fn deno_env_call<'a>(&mut self, it: &CallExpression<'a>) -> bool {
        let Some(member) = as_member(&it.callee) else {
            return false;
        };
        let is_deno_env = as_member(member.object()).is_some_and(|m| {
            member_name(m).as_deref() == Some("env") && ident(m.object()) == Some("Deno")
        });
        if !is_deno_env {
            return false;
        }
        let span = member.object().span();
        match method(it).as_deref() {
            Some("get" | "has") => match it.arguments.first().and_then(arg_text) {
                Some(name) => self.env_found(name, span, None),
                None => self.unresolved(Family::Env, span, COMPUTED_NAME),
            },
            // `set` et `delete` écrivent.
            Some("set" | "delete") => {}
            // `toObject()`, et toute autre méthode qu'un Deno futur ajouterait.
            _ => self.unresolved(Family::Env, span, WHOLE_ENV),
        }
        for arg in &it.arguments {
            self.visit_argument(arg);
        }
        true
    }

    /// `const { A, B: b, C = "x" } = process.env` et `const env = process.env`.
    pub(super) fn env_declarator<'a>(&mut self, it: &VariableDeclarator<'a>) -> bool {
        let Some(init) = &it.init else { return false };
        if !self.is_env_object(init) {
            return false;
        }
        match &it.id {
            BindingPattern::BindingIdentifier(id) => {
                self.env_aliases.insert(id.name.as_str().to_string());
            }
            BindingPattern::ObjectPattern(object) => {
                for p in &object.properties {
                    match key_name(&p.key) {
                        Some(name) => self.env_read(init, name, p.span, default_of(&p.value)),
                        None => self.unresolved(Family::Env, p.span, COMPUTED_NAME),
                    }
                }
                if let Some(rest) = &object.rest {
                    self.env_whole(rest.span);
                }
            }
            other => self.env_whole(other.span()),
        }
        self.visit_binding_pattern(&it.id);
        true
    }

    /// `const { env: { A, B = "x" }, ...rest } = process`: les noms lus sous `env` sont des
    /// obligations; un reste ou une clé calculée emporte l'objet entier (environnement et
    /// arguments). `env` lié à un nom est un alias, lu d'avance; `argv` est lu par
    /// `argv_declarator`.
    pub(super) fn process_declarator(&mut self, it: &VariableDeclarator<'_>) {
        let (Some(init), BindingPattern::ObjectPattern(object)) = (&it.init, &it.id) else {
            return;
        };
        if !self.is_process(init) {
            return;
        }
        for p in &object.properties {
            match key_name(&p.key).as_deref() {
                Some("env") => self.env_pattern(&p.value),
                // `argv` est lu par `argv_declarator`; `platform`, `cwd`... ne sont pas la surface.
                Some(_) => {}
                None => self.process_leak(p.span),
            }
        }
        if let Some(rest) = &object.rest {
            self.process_leak(rest.span);
        }
    }

    /// Le motif lié à `env` dans une déstructuration de `process` (un niveau de valeur par
    /// défaut au plus: `env: { A } = {}`).
    fn env_pattern(&mut self, pattern: &BindingPattern<'_>) {
        let pattern = match pattern {
            BindingPattern::AssignmentPattern(a) => &a.left,
            other => other,
        };
        match pattern {
            BindingPattern::BindingIdentifier(_) => {}
            BindingPattern::ObjectPattern(object) => {
                for p in &object.properties {
                    match key_name(&p.key) {
                        Some(name) => self.env_found(name, p.span, default_of(&p.value)),
                        None => self.unresolved(Family::Env, p.span, COMPUTED_NAME),
                    }
                }
                if let Some(rest) = &object.rest {
                    self.env_whole(rest.span);
                }
            }
            other => self.env_whole(other.span()),
        }
    }

    /// L'objet `process` part entier: l'environnement et les arguments qu'on y lira ailleurs
    /// ne se voient pas.
    pub(super) fn process_leak(&mut self, span: Span) {
        self.unresolved(Family::Env, span, PROCESS_LEAK);
        let line = self.lines.of(span);
        self.argv_sites.push((line, PROCESS_LEAK));
    }

    /// Écriture, déstructuration ou alias par affectation; marque aussi `x.env = process.env`.
    pub(super) fn env_assignment<'a>(&mut self, it: &AssignmentExpression<'a>) -> bool {
        // `options.env = process.env` ne transmet rien encore: la propriété peut être lue
        // ailleurs (`this.env.PORT`), l'objet y est donc un site, lu comme tout autre usage.
        let member = target_member(&it.left);
        if it.operator != AssignmentOperator::Assign {
            return false;
        }
        if let Some(member) = member {
            if !self.is_env_object(member.object()) {
                return false;
            }
            if let MemberExpression::ComputedMemberExpression(c) = member {
                self.visit_expression(&c.expression);
            }
            self.visit_expression(&it.right);
            return true;
        }
        if !self.is_env_object(&it.right) {
            return false;
        }
        match &it.left {
            AssignmentTarget::ObjectAssignmentTarget(target) => self.env_target(&it.right, target),
            AssignmentTarget::AssignmentTargetIdentifier(id) => {
                self.env_aliases.insert(id.name.as_str().to_string());
            }
            other => self.env_whole(other.span()),
        }
        true
    }

    /// `({ A, B: b } = process.env)`.
    fn env_target(&mut self, object: &Expression<'_>, target: &ObjectAssignmentTarget<'_>) {
        for property in &target.properties {
            match property {
                AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(p) => {
                    self.env_read(object, p.binding.name.as_str().to_string(), p.span, None);
                }
                AssignmentTargetProperty::AssignmentTargetPropertyProperty(p) => {
                    match key_name(&p.name) {
                        Some(name) => self.env_read(object, name, p.span, None),
                        None => self.unresolved(Family::Env, p.span, COMPUTED_NAME),
                    }
                    if let AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(d) = &p.binding
                    {
                        self.visit_expression(&d.init);
                    }
                }
            }
        }
        if let Some(rest) = &target.rest {
            self.env_whole(rest.span);
        }
    }

    /// Marque l'environnement transmis à un processus lancé: `spawn(cmd, { env: process.env })`
    /// et les autres lanceurs (`is_launcher`); l'objet y part sans être lu par l'app.
    pub(super) fn mark_child_process_env(
        &mut self,
        callee: &Expression<'_>,
        arguments: &[Argument<'_>],
    ) {
        if !self.is_launcher(callee) {
            return;
        }
        self.mark_env_options(arguments);
    }

    /// `new Worker(fichier, { env: process.env })` de `worker_threads` (ou le `Worker` global).
    pub(super) fn mark_worker_env(&mut self, callee: &Expression<'_>, arguments: &[Argument<'_>]) {
        let worker = match ident(callee) {
            Some(name) => match self.imports.local(name) {
                Some((package, imported)) => {
                    package == "worker_threads" && imported == Some("Worker")
                }
                None => name == "Worker" && !self.bindings.is_ambiguous(name),
            },
            None => as_member(callee).is_some_and(|m| {
                member_name(m).as_deref() == Some("Worker")
                    && self.is_module(m.object(), "worker_threads")
            }),
        };
        if worker {
            self.mark_env_options(arguments);
        }
    }

    /// Une fonction qui lance un processus: importée de `child_process` sous un nom de
    /// `CHILD_PROCESS_LAUNCHERS` (`spawn`, `cp.spawn`, `require("child_process").spawn`), ou
    /// importée d'un paquet de `LAUNCHER_PACKAGES` (`execa`, `execa.sync`).
    fn is_launcher(&self, callee: &Expression<'_>) -> bool {
        let callee = callee.get_inner_expression();
        if let Some(name) = ident(callee) {
            return match self.imports.local(name) {
                Some(("child_process", Some(imported))) => {
                    CHILD_PROCESS_LAUNCHERS.contains(&imported)
                }
                Some((package, _)) => LAUNCHER_PACKAGES.contains(&package),
                None => false,
            };
        }
        let Some(member) = as_member(callee) else {
            return false;
        };
        let object = member.object();
        let child_process = member_name(member)
            .is_some_and(|m| CHILD_PROCESS_LAUNCHERS.contains(&m.as_str()))
            && self.is_module(object, "child_process");
        child_process
            || LAUNCHER_PACKAGES
                .iter()
                .any(|package| self.is_module(object, package))
    }

    /// `expr` est le module `package` entier: un import par défaut ou d'espace de noms, ou
    /// `require(package)` écrit sur place.
    pub(super) fn is_module(&self, expr: &Expression<'_>, package: &str) -> bool {
        let expr = expr.get_inner_expression();
        if let Some(name) = ident(expr) {
            return !self.bindings.is_ambiguous(name)
                && self.imports.local(name) == Some((package, None));
        }
        as_call(expr)
            .and_then(CallExpression::common_js_require)
            .is_some_and(|lit| package_of(&lit.value.display().to_string()) == package)
    }

    /// `{ env: process.env }` ou `{ env: { ...process.env, X } }` parmi les arguments.
    fn mark_env_options(&mut self, arguments: &[Argument<'_>]) {
        for arg in arguments {
            let options = arg.as_expression().and_then(object_of);
            if let Some(env) = options.and_then(|o| prop(o, "env")) {
                self.mark_forwarded(env, 0);
            }
        }
    }

    /// Marque `expr` s'il est l'environnement, ou un objet qui l'étale: `{ ...process.env, X }`.
    fn mark_forwarded(&mut self, expr: &Expression<'_>, depth: usize) {
        if depth > MAX_DEPTH {
            return;
        }
        let inner = expr.get_inner_expression();
        if self.is_env_object(inner) {
            self.forwarded.insert(inner.span().start);
        }
        if let Expression::ObjectExpression(object) = inner {
            for property in &object.properties {
                if let ObjectPropertyKind::SpreadProperty(spread) = property {
                    self.mark_forwarded(&spread.argument, depth + 1);
                }
            }
        }
    }
}
