//! Détecteur de surface pour TypeScript/JavaScript: commandes, drapeaux, routes et variables
//! d'environnement, lus dans l'arbre syntaxique (jamais dans le texte: chaînes et commentaires
//! ne comptent pas).
//!
//! Le détecteur échoue du côté sûr: un site vu mais impossible à énumérer (nom calculé, objet
//! d'options passé en variable, `process.argv` lu à la main, serveur HTTP brut...) est listé dans
//! `Surface::unresolved` avec sa raison, jamais ignoré.

use std::collections::{HashMap, HashSet};

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentExpression, BinaryExpression, CallExpression, ComputedMemberExpression,
    ExportSpecifier, IdentifierReference, NewExpression, StaticMemberExpression, SwitchStatement,
    TSClassImplements, TSInterfaceDeclaration, TSTypeAliasDeclaration, TSTypeName, TSTypeQuery,
    TSTypeReference, UnaryExpression, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{SourceType, Span};

use super::Family;
use super::surface::{Found, Surface, UnresolvedInFile};
use bindings::Bindings;
use constants::Constants;
use imports::Imports;
use syntax::Lines;

mod bindings;
mod cli;
mod constants;
mod env;
mod imports;
#[cfg(test)]
mod leak_tests;
mod leaks;
mod manual;
mod mounts;
mod packages;
mod parsed;
mod routes;
mod strings;
mod syntax;
#[cfg(test)]
mod tests;

/// Les paquets d'analyse d'arguments qu'aucun détecteur ne lit.
const UNSUPPORTED_PARSERS: &[&str] = &[
    "minimist",
    "meow",
    "cac",
    "arg",
    "command-line-args",
    "oclif",
    "@oclif/core",
    "clipanion",
    "citty",
    "sade",
    "mri",
    "caporal",
    "@caporal/core",
    "yargs-parser",
    "optionator",
    "nopt",
    "getopts",
];

/// Les frameworks de serveur dont on lit les routes (noms de paquet).
const FRAMEWORKS: &[&str] = &[
    "express",
    "koa-router",
    "@koa/router",
    "fastify",
    "hono",
    "@tinyhttp/app",
    "restify",
    "polka",
    "itty-router",
    "@hapi/hapi",
];

/// Les modules HTTP de Node: leurs `createServer` sont des serveurs bruts.
const HTTP_MODULES: &[&str] = &["http", "https", "http2"];

/// Les bibliothèques de configuration par l'environnement qu'aucun détecteur ne lit: les noms
/// qu'elles lisent ne sont pas visibles. `dotenv` n'en fait pas partie: ses lectures passent par
/// `process.env`.
const ENV_LIBRARIES: &[&str] = &[
    "env-var",
    "envalid",
    "convict",
    "config",
    "nconf",
    "@nestjs/config",
    "@t3-oss/env-core",
    "@t3-oss/env-nextjs",
    "znv",
    "dotenv-safe",
    "dotenv-flow",
];

/// Les frameworks de serveur dont aucun détecteur ne lit les routes (paquets exacts). Next, Remix,
/// SvelteKit et Nuxt n'y sont pas: leurs routes sont des fichiers, lus par `file_convention`.
const OTHER_SERVERS: &[&str] = &[
    "@nestjs/common",
    "@nestjs/core",
    "h3",
    "nitropack",
    "@trpc/server",
    "@apollo/server",
    "graphql-yoga",
    "type-graphql",
    "socket.io",
    "ws",
    "elysia",
    "moleculer",
];

/// Les préfixes de paquets de la même famille (`@remix-run/node`, `apollo-server-express`...).
const OTHER_SERVER_PREFIXES: &[&str] = &["apollo-server", "@elysiajs/", "@adonisjs/"];

/// La profondeur maximale de toute récursion sur l'arbre: au-delà, le résultat est «non résolu».
use super::facts::MAX_DEPTH;

/// Les paquets de commander.
const COMMANDER: &[&str] = &["commander", "@commander-js/extra-typings"];

/// La surface déclarée par un fichier TS/JS (`path` relatif au dépôt, séparateurs `/`), lue sur
/// une pile proportionnée au fichier.
pub(super) fn surface(path: &str, source: &str) -> Surface {
    super::facts::on_stack_for(source, &|| read_surface(path, source))
}

fn read_surface(path: &str, source: &str) -> Surface {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, source_type).parse();
    let lines = Lines::new(source);
    let imports = Imports::read(&ret.program, &lines);
    let mut collector = Collector::new(lines, imports);
    collector.added = cli::Added::read(&ret.program);
    collector.bindings = Bindings::read(&ret.program);
    collector.constants = Constants::read(&ret.program);
    collector.seed_env_aliases(&ret.program);
    if let Some(convention) = manual::file_convention(path, &collector.imports) {
        collector.unresolved_at(
            Family::Route,
            1,
            &format!("file-based route ({convention})"),
        );
    }
    collector.visit_program(&ret.program);
    leaks::find(&mut collector, &ret.program);
    parsed::find(&mut collector, &ret.program);
    strings::find(&mut collector, &ret.program);
    collector.finish()
}

/// Ce que les imports du fichier disent des bibliothèques en jeu.
struct Libs {
    commander: bool,
    yargs: bool,
    util: bool,
    /// Les paquets des frameworks de serveur importés.
    frameworks: Vec<&'static str>,
}

impl Libs {
    fn of(imports: &Imports) -> Self {
        let frameworks: Vec<&'static str> = FRAMEWORKS
            .iter()
            .copied()
            .filter(|package| imports.has(&[*package]))
            .collect();
        Self {
            commander: imports.has(COMMANDER),
            yargs: imports.has(&["yargs"]),
            util: imports.has(&["util"]),
            frameworks,
        }
    }

    fn has_framework(&self, name: &str) -> bool {
        self.frameworks.contains(&name)
    }
}

/// Le visiteur: une seule passe, l'état des alias et des portées dans les champs.
struct Collector {
    lines: Lines,
    imports: Imports,
    libs: Libs,
    out: Surface,
    /// Variables qui portent une commande (`const show = program.command("show")`).
    commands: HashMap<String, cli::Scope>,
    /// Variables qui portent une option construite (`const o = new Option("-p, --port")`).
    options: HashMap<String, String>,
    /// Portées des drapeaux des commandes yargs dont on lit le constructeur d'options, la plus
    /// interne en dernier (`None`: la commande par défaut au premier niveau).
    builder_scopes: Vec<Option<String>>,
    /// Variables qui désignent tout l'environnement (`const env = process.env`).
    env_aliases: HashSet<String>,
    /// Débuts des expressions `process.env` transmises telles quelles à un processus enfant.
    forwarded: HashSet<u32>,
    /// Lectures directes des arguments: (ligne, raison).
    argv_sites: Vec<(u32, &'static str)>,
    /// Les noms qui désignent le module `process` (`import proc from 'process'`).
    process_names: HashSet<String>,
    /// Les alias de l'environnement qui viennent de `import.meta.env` (constantes de Vite).
    vite_aliases: HashSet<String>,
    /// Les noms locaux de `env` importé de `hono/adapter`.
    hono_env: HashSet<String>,
    /// Le site des liaisons lues par `c.env` (hono) est déjà signalé.
    hono_bindings_seen: bool,
    /// Les noms importés de `process` sous le nom `argv`.
    argv_names: HashSet<String>,
    /// Débuts des lectures d'arguments passées telles quelles à un analyseur: pas un site.
    allowed_argv: HashSet<u32>,
    /// Variables au pied desquelles on trouve commander ou yargs (l'analyseur ou son résultat).
    parser_vars: HashSet<String>,
    /// Variables qui portent l'objet analyseur lui-même (pas son résultat).
    parser_values: HashSet<String>,
    /// Les lignes déjà signalées comme déclarant sur un analyseur venu d'ailleurs.
    received_lines: HashSet<u32>,
    /// Les bibliothèques sans détecteur déjà signalées (une fois chacune).
    reported_libs: HashSet<String>,
    /// Variables qui portent le chemin de la requête (`const { pathname } = new URL(req.url)`).
    path_aliases: HashSet<String>,
    /// Variables qui portent une adresse construite sur ce chemin (`new URL(req.url, base)`).
    url_aliases: HashSet<String>,
    /// Le fichier importe un serveur: une comparaison du chemin de la requête y est un routage.
    serves: bool,
    /// Ce que chaque variable est, pour décider si `x.get("/p", h)` est une route.
    origins: HashMap<String, routes::Origin>,
    /// Les sous-commandes passées à `addCommand` (qui les distingue du programme racine).
    added: cli::Added,
    /// Le nombre de liaisons de chaque nom: au-delà d'une, son origine n'est pas prouvée.
    bindings: Bindings,
    /// Les constantes de texte, les fonctions et les méthodes de routage détachées du fichier.
    constants: Constants,
    /// Les alias de commande lus (`.alias("x")`): commande, alias, ligne. Rattachés à la fin.
    pending_aliases: Vec<(String, Vec<String>, u32)>,
    /// Les objets de routage créés ici, leurs montages et les routes lues, listées à la fin.
    mounts: mounts::Mounts,
}

impl Collector {
    fn new(lines: Lines, imports: Imports) -> Self {
        let libs = Libs::of(&imports);
        let serves = manual::serves(&imports);
        let mut process_names = HashSet::new();
        let mut argv_names = HashSet::new();
        for local in imports.locals(&["process"]) {
            match local.imported.as_deref() {
                None => {
                    process_names.insert(local.name.clone());
                }
                Some("argv") => {
                    argv_names.insert(local.name.clone());
                }
                Some(_) => {}
            }
        }
        Self {
            lines,
            imports,
            libs,
            out: Surface::default(),
            commands: HashMap::new(),
            options: HashMap::new(),
            builder_scopes: Vec::new(),
            env_aliases: HashSet::new(),
            forwarded: HashSet::new(),
            argv_sites: Vec::new(),
            process_names,
            vite_aliases: HashSet::new(),
            hono_env: HashSet::new(),
            hono_bindings_seen: false,
            argv_names,
            allowed_argv: HashSet::new(),
            parser_vars: HashSet::new(),
            parser_values: HashSet::new(),
            received_lines: HashSet::new(),
            reported_libs: HashSet::new(),
            path_aliases: HashSet::new(),
            url_aliases: HashSet::new(),
            serves,
            origins: HashMap::new(),
            added: cli::Added::default(),
            bindings: Bindings::default(),
            constants: Constants::default(),
            pending_aliases: Vec::new(),
            mounts: mounts::Mounts::default(),
        }
    }

    fn add(
        &mut self,
        family: Family,
        name: String,
        span: Span,
        scope: Option<String>,
        detail: Option<String>,
    ) {
        if family == Family::Env {
            self.recognise(Family::Env, "process.env");
        }
        self.out.found.push(Found {
            family,
            name,
            line: self.lines.of(span),
            scope,
            detail,
        });
    }

    fn unresolved(&mut self, family: Family, span: Span, reason: &str) {
        let line = self.lines.of(span);
        self.unresolved_at(family, line, reason);
    }

    fn unresolved_at(&mut self, family: Family, line: u32, reason: &str) {
        self.out.unresolved.push(UnresolvedInFile {
            family,
            line,
            reason: reason.to_string(),
        });
    }

    /// Un nom importé est employé (pas seulement importé): l'analyseur sert, même sans rien
    /// déclarer, et une bibliothèque sans détecteur est un site non énuméré.
    fn note_use(&mut self, name: &str, span: Span) {
        let Some(package) = self.imports.package_for(name) else {
            return;
        };
        let package = package.to_string();
        let line = self.lines.of(span);
        self.library_used(&package, line);
    }

    /// L'effet de l'emploi d'une bibliothèque, quelle que soit la façon dont on l'atteint.
    fn library_used(&mut self, package: &str, line: u32) {
        if COMMANDER.contains(&package) {
            self.recognise_cli("commander");
        } else if package == "yargs" {
            self.recognise_cli("yargs");
        } else if ENV_LIBRARIES.contains(&package) {
            if self.reported_libs.insert(package.to_string()) {
                let reason =
                    format!("environment is read through {package}, which has no detector");
                self.unresolved_at(Family::Env, line, &reason);
            }
        } else if (OTHER_SERVERS.contains(&package)
            || OTHER_SERVER_PREFIXES.iter().any(|p| package.starts_with(p)))
            && self.reported_libs.insert(package.to_string())
        {
            let reason = format!("routes are declared by {package}, which has no detector");
            self.unresolved_at(Family::Route, line, &reason);
        }
    }

    /// Un analyseur d'arguments est employé: commandes et drapeaux sont tous deux couverts.
    fn recognise_cli(&mut self, library: &str) {
        self.recognise(Family::Command, library);
        self.recognise(Family::Flag, library);
    }

    fn recognise(&mut self, family: Family, library: &str) {
        self.out.recognised.insert((family, library.to_string()));
    }

    /// Les sites qu'on ne peut juger qu'une fois tout le fichier lu.
    fn finish(mut self) -> Surface {
        self.emit_routes();
        self.attach_aliases();
        self.report_unsupported_parsers();
        self.report_raw_arguments();
        self.report_unknown_packages();
        self.out
    }
}

impl<'a> Visit<'a> for Collector {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if self.deno_env_call(it) || self.hono_env_call(it) {
            return;
        }
        self.mark_child_process_env(&it.callee, &it.arguments);
        self.mark_parser_args(it);
        self.require_use(it);
        self.manual_call(it);
        if self.yargs_command(it) {
            return;
        }
        walk::walk_call_expression(self, it);
        self.inspect_call(it);
        self.mount_node_call(it);
    }

    fn visit_new_expression(&mut self, it: &NewExpression<'a>) {
        self.mark_worker_env(&it.callee, &it.arguments);
        walk::walk_new_expression(self, it);
        self.inspect_new(it);
        self.mount_node_new(it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if !self.static_member(it) {
            walk::walk_static_member_expression(self, it);
        }
    }

    fn visit_computed_member_expression(&mut self, it: &ComputedMemberExpression<'a>) {
        if !self.computed_member(it) {
            walk::walk_computed_member_expression(self, it);
        }
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        self.env_alias_use(it);
        self.note_use(it.name.as_str(), it.span);
        self.argv_name_use(it);
        walk::walk_identifier_reference(self, it);
    }

    // Les positions de type et les listes d'export ne font pas «utiliser» un analyseur: un import
    // qui ne sert qu'à typer ne prouve rien.
    // Seule exception: une bibliothèque d'environnement ou de serveur sans détecteur, dont un type
    // (`ConfigService`) suffit à prouver l'usage.
    fn visit_ts_type_reference(&mut self, it: &TSTypeReference<'a>) {
        if let TSTypeName::IdentifierReference(id) = &it.type_name
            && let Some(package) = self.imports.package_for(id.name.as_str())
            && (ENV_LIBRARIES.contains(&package) || OTHER_SERVERS.contains(&package))
        {
            self.note_use(id.name.as_str(), id.span);
        }
    }

    fn visit_ts_type_query(&mut self, _it: &TSTypeQuery<'a>) {}

    fn visit_ts_class_implements(&mut self, _it: &TSClassImplements<'a>) {}

    fn visit_ts_interface_declaration(&mut self, _it: &TSInterfaceDeclaration<'a>) {}

    fn visit_ts_type_alias_declaration(&mut self, _it: &TSTypeAliasDeclaration<'a>) {}

    fn visit_export_specifier(&mut self, _it: &ExportSpecifier<'a>) {}

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if self.env_declarator(it) {
            return;
        }
        self.argv_declarator(it);
        self.process_declarator(it);
        walk::walk_variable_declarator(self, it);
        self.track_declarator(it);
        self.mount_var(it);
        self.manual_declarator(it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        self.track_origin_assignment(it);
        self.mount_assignment(it);
        self.track_parser_assignment(it);
        if !self.env_assignment(it) {
            walk::walk_assignment_expression(self, it);
        }
    }

    fn visit_switch_statement(&mut self, it: &SwitchStatement<'a>) {
        self.manual_switch(it);
        walk::walk_switch_statement(self, it);
    }

    fn visit_binary_expression(&mut self, it: &BinaryExpression<'a>) {
        self.manual_binary(it);
        if !self.env_in_operator(it) {
            walk::walk_binary_expression(self, it);
        }
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if !self.env_delete(it) {
            walk::walk_unary_expression(self, it);
        }
    }
}
