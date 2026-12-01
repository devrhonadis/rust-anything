//! Détecteur de surface pour Python: commandes, drapeaux, routes et variables d'environnement.
//!
//! Le fichier est lu avec tree-sitter, jamais avec des expressions régulières: ni une chaîne ni un
//! commentaire ne peut donc passer pour du code. Les noms passent par les `import` du fichier
//! (`import os as o` puis `o.getenv("X")`), et les variables qui portent un analyseur d'arguments
//! ou une application web sont suivies dans le fichier. Tout site vu mais impossible à énumérer
//! est rangé dans `unresolved`: le registre échoue du côté sûr.

mod argparse;
mod argv;
mod ast;
mod click;
mod config;
mod env;
mod expand;
mod hand;
mod leak;
mod libs;
pub(super) mod manifest;
mod mounts;
mod packages;
mod routes;
mod scope;
mod typer;

#[cfg(test)]
mod tests;

use std::cell::Cell;
use std::collections::{BTreeMap, HashMap, HashSet};

use tree_sitter::Node;

use self::ast::{
    Args, Imports, enclosing_functions, head, is_reference, key, last, parameter_names,
};
use super::Family;
use super::surface::{Found, Surface, UnresolvedInFile};
use crate::lang::syntax::{self, named_children, text};

/// Les analyseurs d'arguments sans détecteur: leur seul import est un site non énuméré.
const OTHER_PARSERS: &[&str] = &[
    "docopt",
    "fire",
    "optparse",
    "getopt",
    "cleo",
    "cement",
    "plac",
    "cyclopts",
    "tap",
    "configargparse",
    "jsonargparse",
    "clize",
    "arguably",
    "cappa",
    "simple_parsing",
    "hydra",
];

/// Les bibliothèques qui lisent l'environnement sans qu'on puisse en énumérer les variables.
const ENV_HELPERS: &[&str] = &[
    "environs", "decouple", "dotenv", "envparse", "environ", "dynaconf",
];

/// Les modules de la bibliothèque standard dont aucun objet n'est un analyseur d'arguments: une
/// variable qui en reçoit un n'est pas un parseur.
const NON_PARSER_MODULES: &[&str] = &[
    "csv",
    "json",
    "io",
    "re",
    "os",
    "sys",
    "pathlib",
    "collections",
    "configparser",
    "xml",
    "html",
    "sqlite3",
    "logging",
    "subprocess",
    "socket",
    "http",
    "urllib",
    "email",
    "datetime",
    "time",
    "random",
    "itertools",
    "functools",
    "string",
    "struct",
    "zipfile",
    "tarfile",
    "shutil",
    "tempfile",
    "threading",
    "queue",
];

/// Les modules de la bibliothèque standard dont un `from m import *` ne lie rien qui déclare une
/// commande, un drapeau ou une route, ni ne lise l'environnement pour l'application.
const STAR_INERT_STDLIB: &[&str] = &[
    "math",
    "cmath",
    "typing",
    "tkinter",
    "turtle",
    "ctypes",
    "decimal",
    "fractions",
    "itertools",
    "functools",
    "collections",
    "enum",
    "dataclasses",
    "string",
    "re",
    "random",
    "statistics",
    "struct",
    "operator",
    "types",
    "abc",
    "copy",
    "pprint",
    "textwrap",
    "json",
    "csv",
    "array",
    "bisect",
    "heapq",
    "numbers",
    "contextlib",
];

/// Les fonctions intégrées qui construisent une valeur ordinaire.
const PLAIN_BUILDERS: &[&str] = &[
    "dict",
    "list",
    "set",
    "tuple",
    "str",
    "int",
    "float",
    "bool",
    "bytes",
    "open",
    "frozenset",
];

/// Les frameworks web sans détecteur.
const OTHER_SERVERS: &[&str] = &[
    "tornado",
    "bottle",
    "falcon",
    "pyramid",
    "cherrypy",
    "litestar",
    "hug",
    "responder",
    "connexion",
    "sanic",
    "pecan",
];

/// Les modules qui définissent des routes qu'un détecteur sait lire.
const ROUTE_MODULES: &[&str] = &[
    "flask",
    "fastapi",
    "starlette",
    "aiohttp",
    "django",
    "quart",
];

/// La surface déclarée par un fichier Python (`path` relatif au dépôt, séparateurs `/`).
pub(super) fn surface(path: &str, source: &str) -> Surface {
    let language = tree_sitter_python::LANGUAGE.into();
    let Some(tree) = syntax::parse(&language, source) else {
        return Surface::default();
    };
    let root = tree.root_node();
    let mut ctx = Ctx::new(root, source);
    ctx.package = path == "__init__.py" || path.ends_with("/__init__.py");
    ctx.read_imports();
    ctx.read_django_mounts();
    ctx.read_mounts();
    ctx.read_configs();
    syntax::walk(root, |node| ctx.visit(node));
    ctx.finish();
    ctx.unknown_packages();
    ctx.out
}

/// La commande qui possède un analyseur d'arguments, telle qu'elle est écrite dans ce fichier.
#[derive(Clone, Debug, PartialEq)]
struct Cmd {
    /// Le chemin de la commande, sous-commandes séparées par une espace; `None` pour la racine.
    path: Option<String>,
    /// `false` quand le rattachement n'est pas déterminé dans ce fichier: parseur reçu d'ailleurs
    /// ou nom de commande qui n'est pas un littéral. Le chemin est alors relatif, et un site le dit.
    certain: bool,
}

impl Cmd {
    fn root() -> Self {
        Self {
            path: None,
            certain: true,
        }
    }

    /// Un parseur venu d'ailleurs (paramètre, import): sa place n'est pas connue ici.
    fn elsewhere() -> Self {
        Self {
            path: None,
            certain: false,
        }
    }

    fn scope(&self) -> Option<String> {
        self.path.clone()
    }

    fn child(&self, name: &str) -> String {
        match &self.path {
            Some(parent) => format!("{parent} {name}"),
            None => name.to_string(),
        }
    }

    fn named(&self, name: &str) -> Self {
        Self {
            path: Some(self.child(name)),
            certain: self.certain,
        }
    }

    /// Une sous-commande dont le nom n'est pas un littéral.
    fn unnamed(&self) -> Self {
        Self {
            path: self.path.clone(),
            certain: false,
        }
    }
}

/// Ce qu'une variable du fichier porte.
#[derive(Clone, Debug)]
enum Var {
    /// Un parseur argparse, avec l'identité de l'appel qui l'a construit (table `parsers`).
    Parser(Cmd, usize),
    Subparsers(Cmd),
    /// Une commande ou un groupe click: l'indice dans la table de `click`.
    Click(usize),
    /// Une application Typer, avec la clé sous laquelle elle est déclarée (vide tant que
    /// l'appel du constructeur n'est pas rangé dans une variable).
    Typer(String),
    /// Une application ou un routeur web, avec sa bibliothèque.
    Web(&'static str),
}

/// Ce qu'on sait d'une expression qui devrait porter un objet suivi.
enum Value {
    Known(Var),
    /// Un paramètre de la fonction englobante: on ne sait pas ce que l'appelant passe.
    Param,
    Unknown,
}

/// Un drapeau trouvé, avant de savoir à quelle commande il appartient.
#[derive(Clone, Debug)]
struct FlagDecl {
    name: String,
    detail: Option<String>,
    line: u32,
}

struct Ctx<'t> {
    root: Node<'t>,
    source: &'t str,
    imports: Imports,
    out: Surface,
    /// Les variables suivies, par clé de portée (`var_key`): `parser` au module,
    /// `parser@<portée>` dans une fonction.
    vars: HashMap<String, Var>,
    /// Les noms (sans portée) de toutes les clés de `vars`, `env_aliases` et `non_parsers`: un
    /// nom absent n'a pas à être résolu.
    var_names: HashSet<String>,
    /// Les variables qui désignent tout l'environnement (`env = os.environ`), par clé de portée.
    env_aliases: HashSet<String>,
    /// Les variables dont la valeur n'est prouvée être aucun parseur (littéral, `csv.reader()`,
    /// classe du fichier sans base), par clé de portée.
    non_parsers: HashSet<String>,
    scopes: scope::Scopes,
    /// Les noms de `__all__`, si le module en définit un.
    all: Option<Vec<String>>,
    /// Le fichier est le `__init__.py` d'un paquet: ses imports sont ce qu'il réexporte.
    package: bool,
    /// Les modules importés par un nom littéral (`importlib.import_module("x")`), avec la ligne.
    loaded: Vec<(String, u32)>,
    /// Les fonctions définies dans le fichier, par nom.
    functions: HashMap<String, Node<'t>>,
    /// Les noms de paramètre de toutes les fonctions du fichier: un nom qui n'y figure pas n'est
    /// jamais un paramètre, sans qu'on ait à remonter l'arbre.
    parameters: HashSet<String>,
    /// Les expressions que chaque fonction du fichier retourne, par nom de fonction.
    returns: HashMap<String, Vec<Node<'t>>>,
    /// Les fonctions dont un site non énuméré est déjà signalé (une fois par fonction).
    reported: HashSet<usize>,
    /// Les classes qui héritent de `BaseSettings`, avec leur configuration.
    settings: HashMap<String, env::Settings<'t>>,
    /// Les classes qui héritent d'une classe de réglages importée: leurs sous-classes aussi.
    foreign_settings: HashSet<String>,
    /// Les classes définies dans le fichier, par nom (modèles imbriqués des réglages).
    classes: HashMap<String, Node<'t>>,
    /// Pour chaque appel, la fonction qui le contient (`None` hors de toute fonction).
    call_owner: HashMap<usize, Option<String>>,
    /// Les fonctions du fichier appelées hors de toute fonction (exécutées au chargement).
    module_calls: HashSet<String>,
    /// Les variables qui portent un objet venu d'un autre module (nom importé, appel d'une
    /// fonction importée): ce qu'on y déclare est nommé, avec un site.
    received: HashSet<String>,
    parsers: argparse::Table,
    leaks: leak::State,
    /// Les variables dont l'origine est prouvée étrangère à un framework web (littéral, `dict()`,
    /// `requests.Session()`...): leurs méthodes `get` ou `route` ne déclarent pas de route.
    others: HashSet<String>,
    /// Les variables construites par une classe de `rest_framework` (routeurs).
    drf: HashSet<String>,
    argv: argv::State,
    hand: hand::State,
    libs: libs::State,
    /// La profondeur courante de `value_of`: une chaîne d'appels de milliers de niveaux s'arrête.
    depth: Cell<usize>,
    click: click::State,
    typer: typer::State,
    /// Les noms qui portent une méthode de route (`route = app.route`), par clé de portée.
    route_aliases: HashMap<String, routes::RouteAlias>,
    /// Pour chaque `path()` de Django inclus par un autre `path()` du fichier, ceux qui l'incluent.
    django_mounts: HashMap<usize, Vec<Node<'t>>>,
    /// Les listes de motifs que le fichier monte par leur nom.
    django_lists: HashSet<String>,
    /// Les préfixes de montage des routes Flask, FastAPI, Starlette et aiohttp.
    mounts: mounts::State,
    /// Les configurations de framework qui lisent l'environnement (Flask, Starlette).
    config: config::State,
}

impl<'t> Ctx<'t> {
    fn new(root: Node<'t>, source: &'t str) -> Self {
        Self {
            root,
            source,
            imports: Imports::read(root, source),
            out: Surface::default(),
            vars: HashMap::new(),
            var_names: HashSet::new(),
            env_aliases: HashSet::new(),
            non_parsers: HashSet::new(),
            scopes: scope::Scopes::read(root, source),
            all: None,
            package: false,
            loaded: Vec::new(),
            functions: HashMap::new(),
            parameters: HashSet::new(),
            returns: HashMap::new(),
            reported: HashSet::new(),
            settings: HashMap::new(),
            foreign_settings: HashSet::new(),
            classes: HashMap::new(),
            call_owner: HashMap::new(),
            module_calls: HashSet::new(),
            received: HashSet::new(),
            parsers: argparse::Table::default(),
            leaks: leak::State::default(),
            others: HashSet::new(),
            drf: HashSet::new(),
            argv: argv::State::default(),
            hand: hand::State::default(),
            libs: libs::State::default(),
            depth: Cell::new(0),
            click: click::State::default(),
            typer: typer::State::default(),
            route_aliases: HashMap::new(),
            django_mounts: HashMap::new(),
            django_lists: HashSet::new(),
            mounts: mounts::State::default(),
            config: config::State::default(),
        }
    }

    fn text(&self, node: Node) -> &'t str {
        text(node, self.source)
    }

    /// Le nom qualifié qu'une expression désigne par un import, sauf si un nom local du même nom
    /// le masque (`def f(os): os.environ`).
    fn qualify(&self, node: Node) -> Option<String> {
        let qualified = self.imports.qualify(node, self.source)?;
        if scope::base_identifier(node).is_some_and(|b| self.scopes.shadows_import(b, self.source))
        {
            return None;
        }
        Some(qualified)
    }

    /// La clé sous laquelle une variable est suivie: son nom, suivi de `@portée` quand une
    /// fonction ou une classe la lie. `self.x` et `cls.x` restent au niveau du fichier.
    fn var_key(&self, node: Node) -> Option<String> {
        let plain = key(node, self.source)?;
        let Some(base) = scope::base_identifier(node) else {
            return Some(plain);
        };
        if matches!(self.text(base), "self" | "cls") {
            return Some(plain);
        }
        Some(match self.scopes.binding(base, self.source) {
            Some(scope) => format!("{plain}@{scope}"),
            None => plain,
        })
    }

    /// La clé de portée de `node` si son nom porte quelque chose de suivi; la recherche par nom
    /// d'abord évite de résoudre la portée de chaque identifiant du fichier.
    fn tracked_key(&self, node: Node) -> Option<String> {
        let plain = key(node, self.source)?;
        if !self.var_names.contains(&plain) {
            return None;
        }
        self.var_key(node)
    }

    /// La variable suivie que `node` désigne à cet endroit.
    fn var(&self, node: Node) -> Option<&Var> {
        self.tracked_key(node).and_then(|k| self.vars.get(&k))
    }

    fn set_var(&mut self, key: String, var: Var) {
        self.var_names.insert(shown(&key).to_string());
        self.vars.insert(key, var);
    }

    fn found(
        &mut self,
        family: Family,
        name: String,
        line: u32,
        scope: Option<String>,
        detail: Option<String>,
    ) {
        self.out.found.push(Found {
            family,
            name,
            line,
            scope,
            detail,
        });
    }

    fn unresolved(&mut self, family: Family, line: u32, reason: impl Into<String>) {
        self.out.unresolved.push(UnresolvedInFile {
            family,
            line,
            reason: reason.into(),
        });
    }

    fn recognise(&mut self, family: Family, library: &str) {
        self.out.recognised.insert((family, library.to_string()));
    }

    /// Les sites qu'un simple `import` suffit à signaler, et la table des fonctions.
    fn read_imports(&mut self) {
        for module in OTHER_PARSERS {
            if let Some(line) = self.imports.line_of(module) {
                let reason = format!("arguments are parsed by {module}, which has no detector");
                self.unresolved(Family::Flag, line, reason.clone());
                self.unresolved(Family::Command, line, reason);
            }
        }
        self.star_imports();
        self.read_definitions();
        self.exported_environment();
    }

    /// `from m import *`: les noms liés ne se voient pas. Pour un module de la bibliothèque
    /// standard dont les exports utiles sont connus (`ast::STAR_NAMES`), ils sont liés et lus comme
    /// par un import nommé; pour un module standard sans surface, rien; pour tout autre module (du
    /// dépôt, d'un paquet, ou standard avec une surface que le détecteur lit par ses noms:
    /// `argparse`, `http.server`...), un site sur chaque famille de surface.
    fn star_imports(&mut self) {
        for (module, at) in self.imports.stars.clone() {
            let bound = ast::STAR_NAMES.iter().any(|(m, _)| *m == module);
            let head = head(&module);
            let inert = !module.starts_with('.')
                && packages::is_stdlib(head)
                && STAR_INERT_STDLIB.contains(&head);
            if bound || inert {
                continue;
            }
            let reason = format!(
                "names are imported with * from {module}; what they declare or read is not followed"
            );
            for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
                self.unresolved(family, at, reason.clone());
            }
        }
    }

    /// Un seul parcours, sans récursion: les fonctions et leurs paramètres, les classes, ce que
    /// chaque fonction retourne, et pour chaque appel la fonction qui le contient.
    fn read_definitions(&mut self) {
        let mut functions = HashMap::new();
        let mut parameters = HashSet::new();
        let mut classes = HashMap::new();
        let mut returns: HashMap<String, Vec<Node<'t>>> = HashMap::new();
        let mut call_owner = HashMap::new();
        let mut module_calls = HashSet::new();
        let mut names: Vec<String> = Vec::new();
        let mut cursor = self.root.walk();
        let mut stack: Vec<(Node<'t>, Option<usize>)> = vec![(self.root, None)];
        while let Some((node, owner)) = stack.pop() {
            let mut inner = owner;
            match node.kind() {
                "function_definition" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        let name = text(name, self.source).to_string();
                        functions.insert(name.clone(), node);
                        parameters.extend(parameter_names(node, self.source));
                        names.push(name);
                        inner = Some(names.len() - 1);
                    }
                }
                // Le corps d'une lambda s'exécute plus tard, quand on l'appelle.
                "lambda" => {
                    names.push("<lambda>".to_string());
                    inner = Some(names.len() - 1);
                }
                "class_definition" => {
                    if let Some(name) = node.child_by_field_name("name") {
                        classes.insert(text(name, self.source).to_string(), node);
                    }
                }
                "return_statement" => {
                    if let (Some(owner), Some(value)) = (owner, named_children(node).first()) {
                        returns
                            .entry(names[owner].clone())
                            .or_default()
                            .push(*value);
                    }
                }
                "call" => {
                    let function = node.child_by_field_name("function");
                    if owner.is_none()
                        && let Some(f) = function.filter(|f| f.kind() == "identifier")
                    {
                        module_calls.insert(text(f, self.source).to_string());
                    }
                    call_owner.insert(node.id(), owner.map(|i| names[i].clone()));
                }
                _ => {}
            }
            let children: Vec<Node<'t>> = node.children(&mut cursor).collect();
            stack.extend(children.into_iter().rev().map(|c| (c, inner)));
        }
        self.functions = functions;
        self.parameters = parameters;
        self.classes = classes;
        self.returns = returns;
        self.call_owner = call_owner;
        self.module_calls = module_calls;
    }

    /// L'appel s'exécute au chargement du module: hors de toute fonction, ou dans une fonction
    /// que le module appelle lui-même (`def main(): cli()` puis `main()`).
    fn runs_at_load(&self, call: Node) -> bool {
        match self.call_owner.get(&call.id()) {
            Some(None) => true,
            Some(Some(function)) => self.module_calls.contains(function),
            None => false,
        }
    }

    /// `__all__` réexporte `environ`, `getenv` ou `argv`: ceux qui l'importent lisent sans qu'on
    /// le voie.
    fn exported_environment(&mut self) {
        let mut exported = Vec::new();
        for statement in named_children(self.root) {
            let Some(assignment) = named_children(statement)
                .into_iter()
                .find(|n| matches!(n.kind(), "assignment" | "augmented_assignment"))
            else {
                continue;
            };
            let (Some(left), Some(right)) = (
                assignment.child_by_field_name("left"),
                assignment.child_by_field_name("right"),
            ) else {
                continue;
            };
            if self.text(left) != "__all__" {
                continue;
            }
            let names = ast::literal_strings(right, self.source).unwrap_or_default();
            self.all
                .get_or_insert_with(Vec::new)
                .extend(names.iter().cloned());
            for name in names {
                if let Some(qualified) = self.imports.resolve(&name) {
                    exported.push((name, qualified.to_string(), syntax::line(assignment)));
                }
            }
        }
        // Sans `__all__`, un `__init__.py` réexporte tout ce qu'il importe.
        if self.package && self.all.is_none() {
            for statement in named_children(self.root) {
                if statement.kind() != "import_from_statement" {
                    continue;
                }
                let mut cursor = statement.walk();
                for item in statement.children_by_field_name("name", &mut cursor) {
                    let local = item.child_by_field_name("alias").unwrap_or(item);
                    let local = self.text(local).to_string();
                    if !local.starts_with('_')
                        && let Some(qualified) = self.imports.resolve(&local)
                    {
                        exported.push((local, qualified.to_string(), syntax::line(statement)));
                    }
                }
            }
        }
        for (name, qualified, at) in exported {
            if env::is_environment(&qualified) || env::is_getenv(&qualified) {
                let reason = format!(
                    "{qualified} is exported as {name}; what importers read is not enumerated"
                );
                self.unresolved(Family::Env, at, reason);
            } else if qualified == "sys.argv" {
                let reason = format!("sys.argv is exported as {name}; it is read elsewhere");
                self.unresolved(Family::Flag, at, reason.clone());
                self.unresolved(Family::Command, at, reason);
            }
        }
    }

    fn visit(&mut self, node: Node<'t>) {
        match node.kind() {
            "call" => self.call(node),
            "assignment" => {
                self.hand_assign(node);
                self.library_assign(node);
                self.assignment(node);
            }
            "comparison_operator" => self.hand_compare(node),
            "match_statement" => self.hand_match(node),
            "augmented_assignment" => self.urlpatterns(node),
            "decorated_definition" => self.decorated(node),
            "function_definition" => self.raw_callable(node),
            "class_definition" => self.class(node),
            "identifier" | "attribute" => self.reference(node),
            _ => {}
        }
    }

    fn call(&mut self, call: Node<'t>) {
        self.dynamic_import(call);
        self.auto_envvar(call);
        self.factory_call(call);
        self.env_call(call);
        self.expansion_call(call);
        self.settings_call(call);
        self.dynamic_code(call);
        self.argparse_call(call);
        self.click_call(call);
        self.typer_call(call);
        self.routes_call(call);
        self.argv_parse_call(call);
        self.hand_call(call);
        self.library_call(call);
        self.config_call(call);
    }

    fn class(&mut self, class: Node<'t>) {
        self.click_class(class);
        self.settings_class(class);
        self.raw_server_class(class);
    }

    /// Une lecture de `os.environ` ou de `sys.argv`, ou une référence à un objet suivi.
    fn reference(&mut self, node: Node<'t>) {
        self.tracked_reference(node);
        self.route_method_reference(node);
        self.django_list_reference(node);
        if node.kind() == "identifier"
            && self
                .tracked_key(node)
                .is_some_and(|k| self.env_aliases.contains(&k))
            && is_reference(node)
            && !self.is_parameter(node)
        {
            self.environ_use(node);
            return;
        }
        // La résolution par les imports est une simple recherche; remonter l'arbre (`is_reference`,
        // `is_parameter`) coûte la profondeur du nœud, on ne le fait que pour un nom importé.
        let Some(qualified) = self.qualify(node) else {
            return;
        };
        if node.kind() == "identifier" && (!is_reference(node) || self.is_parameter(node)) {
            return;
        }
        match qualified.as_str() {
            q if env::is_environment(q) => self.environ_use(node),
            "sys.argv" => self.argv_reference(node),
            q if env::is_getenv(q) => self.getenv_value(node),
            q => {
                self.route_constructor_reference(node, q);
                self.library_reference(node, q);
            }
        }
    }

    /// `exec`, `eval`, `compile` (fonctions intégrées) et `runpy.run_path`/`run_module`: du code
    /// lu dans une chaîne ou un autre fichier s'exécute; ce qu'il déclare ou lit ne se voit pas.
    fn dynamic_code(&mut self, call: Node<'t>) {
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        let what = match self.qualify(function) {
            Some(q) => match q.as_str() {
                "runpy.run_path" | "runpy.run_module" | "builtins.exec" | "builtins.eval"
                | "builtins.compile" => q,
                _ => return,
            },
            None if function.kind() == "identifier" => {
                let name = self.text(function);
                let builtin = matches!(name, "exec" | "eval" | "compile")
                    && !self.functions.contains_key(name)
                    && !self.classes.contains_key(name)
                    && !self.scopes.shadows_import(function, self.source)
                    && self.scopes.binding(function, self.source).is_none()
                    && self.imports.resolve(name).is_none();
                if !builtin {
                    return;
                }
                name.to_string()
            }
            None => return,
        };
        let reason = format!(
            "code is run from a string or another file ({what}); what it declares or reads is not enumerated"
        );
        let at = syntax::line(call);
        for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
            self.unresolved(family, at, reason.clone());
        }
    }

    fn decorated(&mut self, node: Node<'t>) {
        let Some(definition) = node.child_by_field_name("definition") else {
            return;
        };
        let decorators: Vec<Node> = named_children(node)
            .into_iter()
            .filter(|n| n.kind() == "decorator")
            .collect();
        self.click_decorated(definition, &decorators);
        self.typer_decorated(definition, &decorators);
        self.route_decorated(definition, &decorators);
    }

    /// Suit les variables qui portent un analyseur, une application ou une commande.
    fn assignment(&mut self, node: Node<'t>) {
        let Some(left) = node.child_by_field_name("left") else {
            return;
        };
        let (Some(plain), Some(target)) = (key(left, self.source), self.var_key(left)) else {
            return;
        };
        let Some(right) = node.child_by_field_name("right") else {
            return;
        };
        self.environment_alias(left, right, &plain, &target);
        self.route_alias_assign(left, right, &plain, &target);
        self.urlpatterns(node);
        if right.kind() == "call"
            && right
                .child_by_field_name("function")
                .and_then(|f| self.qualify(f))
                .is_some_and(|q| head(&q) == "rest_framework")
        {
            self.drf.insert(plain.clone());
        }
        if self.proven_other(right) {
            self.others.insert(plain.clone());
        } else {
            self.others.remove(&plain);
        }
        let value = self.value_of(right);
        if matches!(value, Value::Unknown) && self.is_received(right) {
            self.received.insert(target.clone());
        } else {
            self.received.remove(&target);
        }
        if matches!(value, Value::Unknown) && self.proven_non_parser(right) {
            self.var_names.insert(plain);
            self.non_parsers.insert(target.clone());
        } else {
            self.non_parsers.remove(&target);
        }
        match value {
            Value::Known(Var::Typer(key)) if key.is_empty() => {
                self.typer_app(&target, right);
                self.set_var(target.clone(), Var::Typer(target));
            }
            Value::Known(var) => {
                self.set_var(target, var);
            }
            Value::Param | Value::Unknown => {
                self.vars.remove(&target);
            }
        }
    }

    /// `env = os.environ`: les lectures de `env` sont celles de l'environnement. Au niveau du
    /// module, sous un nom public, l'alias s'importe d'ailleurs (`from .config import env`):
    /// ce qu'on y lit ne se voit pas ici.
    fn environment_alias(&mut self, left: Node<'t>, right: Node<'t>, plain: &str, target: &str) {
        let whole = left.kind() == "identifier"
            && (self.qualify(right).is_some_and(|q| env::is_environment(&q))
                || (right.kind() == "identifier"
                    && self
                        .tracked_key(right)
                        .is_some_and(|k| self.env_aliases.contains(&k))));
        if !whole {
            self.env_aliases.remove(target);
            return;
        }
        self.recognise(Family::Env, "os");
        self.var_names.insert(plain.to_string());
        self.env_aliases.insert(target.to_string());
        let public = !plain.starts_with('_')
            && self
                .all
                .as_ref()
                .is_none_or(|all| all.iter().any(|n| n == plain));
        if target == plain && public {
            let reason = format!(
                "module-level alias {plain} of the whole environment can be read from other modules"
            );
            self.unresolved(Family::Env, syntax::line(left), reason);
        }
    }

    /// La valeur n'est prouvée être aucun parseur: un littéral, une valeur construite par une
    /// fonction intégrée ou un module de la bibliothèque standard sans parseur, une instance d'une
    /// classe du fichier sans base.
    fn proven_non_parser(&self, node: Node<'t>) -> bool {
        match node.kind() {
            "string"
            | "concatenated_string"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "none"
            | "list"
            | "dictionary"
            | "set"
            | "tuple"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension" => true,
            "call" => {
                let Some(function) = node.child_by_field_name("function") else {
                    return false;
                };
                if let Some(q) = self.qualify(function) {
                    return NON_PARSER_MODULES.contains(&head(&q));
                }
                if function.kind() != "identifier" {
                    return false;
                }
                let name = self.text(function);
                if PLAIN_BUILDERS.contains(&name) {
                    return true;
                }
                self.classes.get(name).is_some_and(|class| {
                    class
                        .child_by_field_name("superclasses")
                        .is_none_or(|bases| {
                            named_children(bases)
                                .iter()
                                .all(|b| self.text(*b) == "object")
                        })
                })
            }
            _ => false,
        }
    }

    /// L'expression porte un objet venu d'un autre module: un nom importé (qui n'est pas d'une
    /// bibliothèque que le détecteur lit déjà), le résultat d'une fonction importée, ou une
    /// variable qui en a reçu un.
    fn is_received(&self, node: Node<'t>) -> bool {
        match node.kind() {
            "identifier" | "attribute" => {
                self.qualify(node).is_some_and(|q| head(&q) != "argparse")
                    || self
                        .var_key(node)
                        .is_some_and(|k| self.received.contains(&k))
            }
            "call" => node
                .child_by_field_name("function")
                .and_then(|f| self.qualify(f))
                .is_some_and(|q| {
                    !matches!(head(&q), "argparse") && !NON_PARSER_MODULES.contains(&head(&q))
                }),
            _ => false,
        }
    }

    fn value_of(&self, node: Node<'t>) -> Value {
        if self.depth.get() >= ast::MAX_DEPTH {
            return Value::Unknown;
        }
        self.depth.set(self.depth.get() + 1);
        let value = self.value_of_inner(node);
        self.depth.set(self.depth.get() - 1);
        value
    }

    fn value_of_inner(&self, node: Node<'t>) -> Value {
        match node.kind() {
            "identifier" if self.is_parameter(node) => Value::Param,
            "identifier" | "attribute" => {
                self.var(node).cloned().map_or(Value::Unknown, Value::Known)
            }
            "call" => self.call_value(node),
            "parenthesized_expression" => named_children(node)
                .first()
                .map_or(Value::Unknown, |inner| self.value_of(*inner)),
            _ => Value::Unknown,
        }
    }

    /// Le nom est un paramètre d'une fonction qui contient `node`.
    fn is_parameter(&self, node: Node) -> bool {
        let name = self.text(node);
        name != "self"
            && name != "cls"
            && self.parameters.contains(name)
            && enclosing_functions(node)
                .any(|f| parameter_names(f, self.source).iter().any(|p| p == name))
    }

    /// L'objet qu'un appel construit ou renvoie, sans rien émettre.
    fn call_value(&self, call: Node<'t>) -> Value {
        let Some(function) = call.child_by_field_name("function") else {
            return Value::Unknown;
        };
        if let Some(var) = self
            .qualify(function)
            .and_then(|q| constructed(&q, call.id()))
        {
            return Value::Known(var);
        }
        if let Some(var) = self.method_value(call) {
            return var;
        }
        self.factory_value(function)
    }

    /// `build_parser()`: une fonction du fichier qui retourne un objet suivi le rend.
    fn factory_value(&self, function: Node<'t>) -> Value {
        if function.kind() != "identifier" {
            return Value::Unknown;
        }
        let Some(returned) = self.returns.get(self.text(function)) else {
            return Value::Unknown;
        };
        for value in returned {
            if matches!(value.kind(), "identifier" | "attribute")
                && let Some(var) = self.var(*value)
                && !matches!(var, Var::Web(_))
            {
                return Value::Known(var.clone());
            }
        }
        Value::Unknown
    }

    /// `importlib.import_module("x")` et `__import__("x")` importent `x` comme `import x`; un nom
    /// calculé charge un module qu'on ne connaît pas (greffons, commandes chargées en boucle). Les
    /// points d'entrée des paquets installés chargent des greffons de la même façon.
    fn dynamic_import(&mut self, call: Node<'t>) {
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        let qualified = self.qualify(function);
        let builtin = qualified.is_none()
            && function.kind() == "identifier"
            && self.text(function) == "__import__";
        let at = syntax::line(call);
        let q = qualified.as_deref().unwrap_or_default();
        if builtin || matches!(q, "importlib.import_module" | "importlib.__import__") {
            let args = Args::read(call, self.source);
            match args
                .get(0, "name")
                .and_then(|n| ast::literal_string(n, self.source))
            {
                // Un import relatif charge un module du dépôt, lu à part.
                Some(name) if name.starts_with('.') => {}
                Some(name) => {
                    let top = name.split('.').next().unwrap_or_default().to_string();
                    self.loaded.push((top, at));
                }
                None => {
                    let reason = "a module is imported by a computed name; what it declares is not enumerated";
                    for family in [Family::Command, Family::Flag, Family::Route, Family::Env] {
                        self.unresolved(family, at, reason);
                    }
                }
            }
        } else if matches!(
            q,
            "importlib.metadata.entry_points"
                | "importlib_metadata.entry_points"
                | "pkg_resources.iter_entry_points"
        ) {
            let reason = "commands may be loaded from installed plugins (entry points); they are not enumerated";
            self.unresolved(Family::Command, at, reason);
            self.unresolved(Family::Flag, at, reason);
        }
    }

    /// `cli(auto_envvar_prefix="APP")`: click lit alors chaque option dans une variable
    /// `APP_<OPTION>` (et `APP_<COMMANDE>_<OPTION>` sous un groupe). La règle exacte dépend du nom
    /// interne de chaque option et du contexte: un site, pas des noms devinés.
    fn auto_envvar(&mut self, call: Node<'t>) {
        if !self.click_imported() && !self.imports.has("typer") {
            return;
        }
        let args = Args::read(call, self.source);
        if let Some(prefix) = args.keyword("auto_envvar_prefix")
            && self.text(prefix) != "None"
        {
            self.unresolved(Family::Env, syntax::line(call), AUTO_ENVVAR);
        }
    }

    /// Les paquets importés que rien ne classe: ni standard, ni lus ou signalés par le
    /// détecteur, ni connus inertes. Une entrée par paquet, à la première ligne.
    fn unknown_packages(&mut self) {
        let mut first: BTreeMap<String, u32> = BTreeMap::new();
        let imported = self.imports.modules().map(|(m, l)| (m.to_string(), l));
        for (module, at) in imported.chain(self.loaded.drain(..)) {
            let entry = first.entry(module).or_insert(at);
            *entry = (*entry).min(at);
        }
        let others: [&[&str]; 4] = [OTHER_PARSERS, ENV_HELPERS, OTHER_SERVERS, ROUTE_MODULES];
        self.out.unknown_packages = first
            .into_iter()
            .filter(|(m, _)| packages::is_unknown(m, &others))
            .collect();
    }

    fn finish(&mut self) {
        if let Some(at) = self.scopes.dynamic {
            let reason = "names are bound at run time (exec, globals()); which object a name holds is not known";
            if !self.vars.is_empty() || !self.non_parsers.is_empty() {
                self.unresolved(Family::Flag, at, reason);
                self.unresolved(Family::Command, at, reason);
            }
            if !self.env_aliases.is_empty() {
                self.unresolved(Family::Env, at, reason);
            }
        }
        self.argparse_finish();
        self.click_finish();
        self.typer_finish();
        self.argv_finish();
        self.mounts_finish();
        self.config_finish();
    }

    /// Un site non énuméré par fonction: les appels suivants de la même fonction le répètent.
    fn once_per_function(&mut self, node: Node) -> bool {
        let id = enclosing_functions(node).next().map_or(0, |f| f.id() + 1);
        self.reported.insert(id)
    }

    /// Un module d'un des frameworks web dont les routes se lisent est importé.
    fn route_framework_imported(&self) -> bool {
        ROUTE_MODULES.iter().any(|m| self.imports.has(m))
    }
}

/// La classe qui contient `node`, la plus proche d'abord.
fn enclosing_class(node: Node) -> Option<Node> {
    std::iter::successors(node.parent(), |n| n.parent()).find(|n| n.kind() == "class_definition")
}

/// Le nom d'un paramètre positionnel, dans la même forme que le détecteur TS/JS: `<path>` quand
/// il est requis, `[path]` quand il est facultatif, `...` quand il prend plusieurs valeurs.
fn positional_name(name: &str, optional: bool, variadic: bool) -> String {
    let dots = if variadic { "..." } else { "" };
    if optional {
        format!("[{name}{dots}]")
    } else {
        format!("<{name}{dots}>")
    }
}

/// Ce qu'un nom qualifié construit quand on l'appelle, pour les objets que le détecteur suit.
fn constructed(qualified: &str, call: usize) -> Option<Var> {
    match (head(qualified), last(qualified)) {
        ("argparse", "ArgumentParser") => Some(Var::Parser(Cmd::root(), call)),
        ("typer", "Typer") => Some(Var::Typer(String::new())),
        ("flask" | "quart", "Flask" | "Quart" | "Blueprint") => Some(Var::Web("flask")),
        ("fastapi", "FastAPI" | "APIRouter") => Some(Var::Web("fastapi")),
        ("starlette", "Starlette" | "Router") => Some(Var::Web("starlette")),
        ("aiohttp", "Application" | "RouteTableDef") => Some(Var::Web("aiohttp")),
        _ => None,
    }
}

/// Le nom d'un drapeau parmi ses écritures: la première option longue, les autres vont dans le
/// détail. `None` sans écriture.
fn flag_names(spellings: &[String]) -> Option<(String, Option<String>)> {
    let primary = spellings
        .iter()
        .find(|s| s.starts_with("--"))
        .or_else(|| spellings.first())?;
    let rest: Vec<&str> = spellings
        .iter()
        .filter(|s| *s != primary)
        .map(String::as_str)
        .collect();
    let detail = (!rest.is_empty()).then(|| rest.join(", "));
    Some((primary.clone(), detail))
}

const AUTO_ENVVAR: &str = "options are read from environment variables under auto_envvar_prefix; their names are not enumerated";

/// Le nom d'une clé de variable, sans sa portée.
fn shown(key: &str) -> &str {
    key.split('@').next().unwrap_or(key)
}

/// Un extrait de code sur une seule ligne et court, pour un détail.
fn clip(text: &str) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() > 40 {
        format!("{}...", flat.chars().take(40).collect::<String>())
    } else {
        flat
    }
}
