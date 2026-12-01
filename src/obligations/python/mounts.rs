//! Les préfixes de montage des routes: `Blueprint(url_prefix=...)` et `register_blueprint` de
//! Flask, `APIRouter(prefix=...)` et `include_router` de FastAPI, `Mount` et `mount` de Starlette,
//! `add_subapp` et `add_routes` d'aiohttp.
//!
//! Les montages sont lus une fois, avant le parcours et sans dépendre de l'ordre des instructions:
//! chaque objet qui porte des routes (un « conteneur ») reçoit la liste des préfixes sous lesquels
//! il est servi, composés selon la règle de jointure du framework. Ce qui ne se compose pas (un
//! préfixe calculé, un montage dans un autre fichier, un parent inconnu, un nom affecté deux fois)
//! laisse le chemin relatif, marqué dans le détail, et un site qui le dit.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use tree_sitter::Node;

use super::ast::{Args, head, key, last, literal_string, method_call};
use super::{Ctx, Var, clip, constructed};
use crate::lang::syntax::{self, line, named_children};
use crate::obligations::Family;

/// Le détail d'une route dont le chemin est relatif à un préfixe qu'on n'a pas lu (le même texte
/// que le détecteur TS/JS).
pub(super) const RELATIVE: &str = "relative to a mount prefix that was not read";

/// La fin de la raison de chaque site de montage.
const TAIL: &str = "listed paths under it are relative";

/// Combien de montages imbriqués on suit au plus.
const MAX_NESTING: usize = 16;

/// Combien de préfixes composés on garde au plus par conteneur, et de montages par enfant.
const MAX_PREFIXES: usize = 64;

/// Combien d'éléments de listes de routes on lit au plus.
const MAX_ITEMS: usize = 20_000;

/// Une valeur de préfixe: un littéral, ou le texte d'une expression calculée.
#[derive(Clone, Debug)]
enum Piece {
    Literal(String),
    Computed(String),
}

/// Comment un montage compose le préfixe du parent avec celui de l'enfant.
#[derive(Clone, Copy, Debug)]
enum Join {
    /// `register_blueprint(bp, url_prefix=...)`: le préfixe du montage remplace celui du
    /// constructeur, puis se joint à celui du parent par une seule barre oblique.
    Flask,
    /// `include_router(r, prefix=...)`: parent + préfixe du montage + préfixe du routeur.
    Include,
    /// `Mount("/m", ...)`, `app.mount("/m", sub)`: parent + chemin sans barre finale.
    Mount,
    /// `add_subapp("/p", sub)`: parent + préfixe sans barre finale.
    Subapp,
    /// `add_routes(table)`, `Mount(app=sub)`: les routes passent telles quelles.
    Same,
}

/// Un objet qui porte des routes.
struct Container {
    library: &'static str,
    /// Un Blueprint, un APIRouter ou un `Mount` ne sert rien tant qu'il n'est pas monté.
    needs_mount: bool,
    /// Le préfixe du constructeur, avec son mot-clé.
    own: Option<(&'static str, Piece)>,
    name: String,
    line: u32,
    /// Combien de fois le nom est affecté dans le fichier.
    assignments: usize,
    /// Combien d'appels de constructeur sont rangés sous ce nom.
    constructors: usize,
    /// Un objet que le fichier ne construit pas (paramètre, import): son préfixe est inconnu.
    pseudo: bool,
}

#[derive(Clone)]
struct Edge {
    parent: String,
    at: Option<(&'static str, Piece)>,
    join: Join,
    line: u32,
}

/// Les préfixes d'un conteneur (`None`: aucun préfixe, la forme de Flask), ceux qui sont relatifs
/// à un préfixe qu'on n'a pas lu, et les raisons des branches qu'on ne compose pas.
#[derive(Clone, Default)]
struct Resolution {
    prefixes: Vec<Option<String>>,
    relative: Vec<Option<String>>,
    open: Vec<(u32, String)>,
}

#[derive(Default)]
pub(super) struct State {
    containers: BTreeMap<String, Container>,
    /// Les montages de chaque conteneur, par clé de l'enfant.
    edges: BTreeMap<String, Vec<Edge>>,
    /// Les routes rattachées par la syntaxe (`Route` dans un `Mount`, `web.get` dans
    /// `add_routes`): leurs conteneurs, par identité de l'appel.
    members: HashMap<usize, Vec<String>>,
    /// Le conteneur de chaque appel de constructeur.
    constructors: HashMap<usize, String>,
    resolved: HashMap<String, Resolution>,
    /// Les conteneurs dont une route est listée ici alors qu'une branche ne se compose pas.
    used: BTreeSet<String>,
    /// Les sites signalés quoi qu'il arrive.
    sites: Vec<(u32, String)>,
}

impl State {
    fn add_edge(&mut self, child: String, edge: Edge) {
        let edges = self.edges.entry(child).or_default();
        if edges.len() < MAX_PREFIXES {
            edges.push(edge);
        }
    }

    /// Un conteneur que le fichier ne construit pas, nommé par son texte.
    fn pseudo(&mut self, name: &str, at: u32) -> String {
        let k = format!("?{name}");
        self.containers.entry(k.clone()).or_insert(Container {
            library: "",
            needs_mount: true,
            own: None,
            name: name.to_string(),
            line: at,
            assignments: 1,
            constructors: 0,
            pseudo: true,
        });
        k
    }

    fn resolve(&mut self, key: &str) -> Resolution {
        let mut stack = Vec::new();
        self.resolve_at(key, &mut stack)
    }

    fn resolve_at(&mut self, key: &str, stack: &mut Vec<String>) -> Resolution {
        if let Some(done) = self.resolved.get(key) {
            return done.clone();
        }
        let Some(c) = self.containers.get(key) else {
            return Resolution {
                prefixes: vec![None],
                ..Resolution::default()
            };
        };
        let name = c.name.clone();
        let (library, needs_mount, at, pseudo) = (c.library, c.needs_mount, c.line, c.pseudo);
        let own = c.own.clone();
        let reassigned = c.assignments > 1;
        let rebuilt = c.constructors > 1;
        if stack.iter().any(|k| k == key) || stack.len() >= MAX_NESTING {
            return Resolution {
                relative: vec![None],
                open: vec![(
                    at,
                    format!("the mounts of {name} form a cycle or nest too deeply; {TAIL}"),
                )],
                ..Resolution::default()
            };
        }
        let edges = self.edges.get(key).cloned().unwrap_or_default();
        let own_literal = match &own {
            Some((_, Piece::Literal(s))) => Some(s.clone()),
            _ => None,
        };
        let mut out = Resolution::default();
        if pseudo {
            out.relative.push(None);
            out.open.push((
                at,
                format!(
                    "{name} is not built in this file and may be mounted under a prefix; {TAIL}"
                ),
            ));
        } else if let Some((keyword, Piece::Computed(text))) = &own {
            out.relative.push(None);
            out.open.push((
                at,
                format!("{name} has a prefix that is not a literal ({keyword}={text}); {TAIL}"),
            ));
        } else if reassigned && (needs_mount || own.is_some() || rebuilt || !edges.is_empty()) {
            // Le nom désigne plusieurs objets: lequel est monté où ne se lit pas.
            out.relative.push(own_literal.clone());
            out.open.push((
                at,
                format!(
                    "{name} is assigned more than once; which object is mounted where is not known; {TAIL}"
                ),
            ));
        } else {
            if edges.is_empty() {
                if needs_mount {
                    out.relative.push(own_literal.clone());
                    let described = match &own_literal {
                        Some(p) if !p.is_empty() => format!("{name} (prefix \"{p}\")"),
                        _ => name.clone(),
                    };
                    out.open.push((
                        at,
                        format!("{described} is not mounted in this file; {TAIL}"),
                    ));
                } else {
                    out.prefixes.push(None);
                }
            }
            stack.push(key.to_string());
            for edge in edges {
                let mounted_at = match &edge.at {
                    Some((keyword, Piece::Computed(text))) => {
                        out.open.push((
                            edge.line,
                            format!(
                                "{name} is mounted under a prefix that is not a literal ({keyword}={text}); {TAIL}"
                            ),
                        ));
                        // FastAPI garde le préfixe du routeur derrière celui du montage.
                        out.relative.push(match edge.join {
                            Join::Include => own_literal.clone(),
                            _ => None,
                        });
                        continue;
                    }
                    Some((_, Piece::Literal(s))) => Some(s.clone()),
                    None => None,
                };
                let parent = self.resolve_at(&edge.parent, stack);
                out.open.extend(parent.open);
                let branches = parent
                    .prefixes
                    .into_iter()
                    .map(|p| (p, false))
                    .chain(parent.relative.into_iter().map(|p| (p, true)));
                for (p, relative) in branches {
                    let joined = join(
                        edge.join,
                        library,
                        p.as_deref(),
                        mounted_at.as_deref(),
                        own_literal.as_deref(),
                    );
                    match joined {
                        Ok(prefix) => {
                            let list = if relative {
                                &mut out.relative
                            } else {
                                &mut out.prefixes
                            };
                            if list.len() < MAX_PREFIXES {
                                list.push(prefix);
                            }
                        }
                        Err(why) => out.open.push((
                            edge.line,
                            format!("{name} is mounted under prefix {why}; {TAIL}"),
                        )),
                    }
                }
            }
            stack.pop();
        }
        for list in [&mut out.prefixes, &mut out.relative] {
            list.sort();
            list.dedup();
        }
        out.open.sort();
        out.open.dedup();
        self.resolved.insert(key.to_string(), out.clone());
        out
    }

    /// Le conteneur a un préfixe écrit quelque part: s'il ne se compose pas, un site le dit
    /// même sans route listée ici (ses routes peuvent être déclarées dans un autre fichier).
    fn has_prefix(&self, key: &str) -> bool {
        let given = |p: &Option<(&'static str, Piece)>| match p {
            Some((_, Piece::Literal(s))) => !s.is_empty(),
            Some((_, Piece::Computed(_))) => true,
            None => false,
        };
        self.containers.get(key).is_some_and(|c| given(&c.own))
            || self
                .edges
                .get(key)
                .is_some_and(|edges| edges.iter().any(|e| given(&e.at)))
    }
}

/// Le préfixe du parent composé avec le montage, selon le framework; `Err` quand le framework
/// refuse le préfixe (l'application ne démarre pas).
fn join(
    join: Join,
    library: &str,
    parent: Option<&str>,
    at: Option<&str>,
    own: Option<&str>,
) -> Result<Option<String>, String> {
    let base = parent.unwrap_or_default();
    match join {
        Join::Flask => {
            // `BlueprintSetupState`: le préfixe du montage, sinon celui du constructeur, joint au
            // préfixe du parent par une seule barre oblique quand les deux sont donnés.
            let bp = at.or(own).filter(|b| !b.is_empty());
            let parent = parent.filter(|s| !s.is_empty());
            Ok(match (parent, bp) {
                (Some(s), Some(b)) => Some(format!(
                    "{}/{}",
                    s.trim_end_matches('/'),
                    b.trim_start_matches('/')
                )),
                (None, b) => b.map(str::to_string),
                (Some(s), None) => Some(s.to_string()),
            })
        }
        Join::Include => {
            // FastAPI refuse un préfixe qui ne commence pas par `/` ou qui finit par `/`.
            for p in [at, own].into_iter().flatten() {
                if !p.is_empty() && (!p.starts_with('/') || p.ends_with('/')) {
                    return Err(format!("\"{p}\", which {library} refuses"));
                }
            }
            Ok(Some(format!(
                "{base}{}{}",
                at.unwrap_or_default(),
                own.unwrap_or_default()
            )))
        }
        Join::Mount => {
            let path = at.unwrap_or_default();
            if !path.is_empty() && !path.starts_with('/') {
                return Err(format!("\"{path}\", which starlette refuses"));
            }
            Ok(Some(format!(
                "{base}{}{}",
                path.trim_end_matches('/'),
                own.unwrap_or_default()
            )))
        }
        Join::Subapp => {
            let given = at.unwrap_or_default();
            let prefix = given.trim_end_matches('/');
            if prefix.is_empty() || !prefix.starts_with('/') {
                return Err(format!("\"{given}\", which aiohttp refuses"));
            }
            Ok(Some(format!("{base}{prefix}")))
        }
        Join::Same => Ok(parent.map(str::to_string)),
    }
}

/// Le chemin d'une route sous un préfixe: la jointure de `BlueprintSetupState.add_url_rule` pour
/// Flask, la concaténation pour les autres.
fn compose(library: &str, prefix: Option<&str>, path: &str) -> String {
    match prefix {
        None => path.to_string(),
        Some(prefix) if library == "flask" => {
            if path.is_empty() {
                prefix.to_string()
            } else {
                format!(
                    "{}/{}",
                    prefix.trim_end_matches('/'),
                    path.trim_start_matches('/')
                )
            }
        }
        Some(prefix) => format!("{prefix}{path}"),
    }
}

/// Le détail d'une route relative: le gestionnaire, puis la marque.
pub(super) fn relative_detail(detail: Option<String>) -> String {
    match detail {
        Some(d) => format!("{d}; {RELATIVE}"),
        None => RELATIVE.to_string(),
    }
}

/// Où un constructeur prend son préfixe ou ses routes: mot-clé, et position quand l'argument
/// peut être positionnel.
type Slot = Option<(&'static str, Option<usize>)>;

/// Ce qu'un constructeur de framework construit: besoin d'être monté, préfixe, routes.
fn shape(library: &str, name: &str) -> (bool, Slot, Slot) {
    match (library, name) {
        // `Blueprint(name, import_name, static_folder, static_url_path, template_folder,
        // url_prefix, ...)`.
        ("flask", "Blueprint") => (true, Some(("url_prefix", Some(5))), None),
        // `APIRouter(*, prefix=..., routes=...)`: tout est nommé.
        ("fastapi", "APIRouter") => (true, Some(("prefix", None)), Some(("routes", None))),
        ("fastapi", _) => (false, None, Some(("routes", None))),
        // `Starlette(debug=False, routes=None, ...)`, `Router(routes=None, ...)`.
        ("starlette", "Starlette") => (false, None, Some(("routes", Some(1)))),
        ("starlette", _) => (false, None, Some(("routes", Some(0)))),
        _ => (false, None, None),
    }
}

impl<'t> Ctx<'t> {
    /// Un préfixe donné en argument: un littéral, une expression calculée, rien pour `None`.
    fn piece(&self, node: Option<Node<'t>>) -> Option<Piece> {
        let node = node?;
        if node.kind() == "none" {
            return None;
        }
        Some(match literal_string(node, self.source) {
            Some(s) => Piece::Literal(s),
            None => Piece::Computed(clip(self.text(node))),
        })
    }

    /// Le constructeur de framework qu'un appel désigne, avec son nom.
    fn web_constructor(&self, call: Node<'t>) -> Option<(&'static str, String)> {
        let function = call.child_by_field_name("function")?;
        let qualified = self.qualify(function)?;
        match constructed(&qualified, call.id())? {
            Var::Web(library) => Some((library, last(&qualified).to_string())),
            _ => None,
        }
    }

    fn qualified_last(&self, call: Node<'t>) -> Option<(String, String)> {
        if call.kind() != "call" {
            return None;
        }
        let q = self.qualify(call.child_by_field_name("function")?)?;
        Some((head(&q).to_string(), last(&q).to_string()))
    }

    /// `Mount(...)` de Starlette ou de FastAPI.
    fn is_mount(&self, call: Node<'t>) -> bool {
        self.qualified_last(call).is_some_and(|(head, name)| {
            matches!(head.as_str(), "starlette" | "fastapi") && name == "Mount"
        })
    }

    /// `Route`, `WebSocketRoute`, `APIRoute`, `APIWebSocketRoute` de Starlette ou FastAPI, ou
    /// `web.get(...)` d'aiohttp.
    fn is_member_route(&self, call: Node<'t>) -> bool {
        self.qualified_last(call)
            .is_some_and(|(head, name)| match head.as_str() {
                "starlette" | "fastapi" => matches!(
                    name.as_str(),
                    "Route" | "WebSocketRoute" | "APIRoute" | "APIWebSocketRoute"
                ),
                "aiohttp" => matches!(
                    name.as_str(),
                    "get"
                        | "post"
                        | "put"
                        | "patch"
                        | "delete"
                        | "head"
                        | "options"
                        | "view"
                        | "route"
                ),
                _ => false,
            })
    }

    /// La clé du conteneur qu'un receveur désigne: `app.router` est l'application.
    fn mount_key(&self, receiver: Node<'t>) -> Option<String> {
        if receiver.kind() == "attribute"
            && receiver
                .child_by_field_name("attribute")
                .is_some_and(|a| self.text(a) == "router")
            && let Some(object) = receiver.child_by_field_name("object")
            && let Some(found) = self.mount_key(object)
        {
            return Some(found);
        }
        if receiver.kind() == "call" {
            return self.mounts.constructors.get(&receiver.id()).cloned();
        }
        let k = self.var_key(receiver)?;
        self.mounts.containers.contains_key(&k).then_some(k)
    }

    /// Les conteneurs d'une route déclarée par `call`: ceux qui la reçoivent dans une liste, ou
    /// le receveur de la méthode quand c'est un conteneur. Vide: la route est à la racine.
    pub(super) fn route_place(&self, call: Node<'t>) -> Vec<String> {
        if let Some(members) = self.mounts.members.get(&call.id()) {
            return members.clone();
        }
        method_call(call, self.source)
            .and_then(|(receiver, _)| self.mount_key(receiver))
            .into_iter()
            .collect()
    }

    /// Le conteneur d'un receveur de méthode de route pris comme valeur (`get = app.get`).
    pub(super) fn receiver_place(&self, receiver: Node<'t>) -> Vec<String> {
        self.mount_key(receiver).into_iter().collect()
    }

    /// Les chemins d'une route déclarée dans `place`: un par préfixe composé, et les chemins
    /// relatifs (marqués `true`) des branches qui ne se composent pas.
    pub(super) fn mounted_paths(&mut self, place: &[String], path: &str) -> Vec<(String, bool)> {
        if place.is_empty() {
            return vec![(path.to_string(), false)];
        }
        let mut out = Vec::new();
        for key in place {
            let resolution = self.mounts.resolve(key);
            let library = self.mounts.containers.get(key).map_or("", |c| c.library);
            for prefix in &resolution.prefixes {
                out.push((compose(library, prefix.as_deref(), path), false));
            }
            for prefix in &resolution.relative {
                out.push((compose(library, prefix.as_deref(), path), true));
            }
            if !resolution.open.is_empty() {
                self.mounts.used.insert(key.clone());
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// Les sites des montages: ceux des conteneurs dont une route est listée relative, ceux des
    /// préfixes écrits qui ne se composent pas, et ceux signalés à la lecture.
    pub(super) fn mounts_finish(&mut self) {
        let keys: Vec<String> = self.mounts.containers.keys().cloned().collect();
        let mut sites = std::mem::take(&mut self.mounts.sites);
        for key in keys {
            if self.mounts.used.contains(&key) || self.mounts.has_prefix(&key) {
                sites.extend(self.mounts.resolve(&key).open);
            }
        }
        sites.sort();
        sites.dedup();
        for (at, reason) in sites {
            self.unresolved(Family::Route, at, reason);
        }
    }

    /// Lit les conteneurs et les montages du fichier, avant le parcours.
    pub(super) fn read_mounts(&mut self) {
        if !["flask", "quart", "fastapi", "starlette", "aiohttp"]
            .iter()
            .any(|m| self.imports.has(m))
        {
            return;
        }
        let mut calls = Vec::new();
        let mut assignments = Vec::new();
        syntax::walk(self.root, |node| match node.kind() {
            "call" => calls.push(node),
            "assignment" | "augmented_assignment" => assignments.push(node),
            _ => {}
        });
        // Les conteneurs: chaque appel de constructeur, sous le nom qui le reçoit ou son identité.
        let mut counts: HashMap<String, usize> = HashMap::new();
        let mut assigned: HashMap<usize, String> = HashMap::new();
        for assignment in &assignments {
            let Some(left) = assignment.child_by_field_name("left") else {
                continue;
            };
            let Some(k) = self.var_key(left) else {
                continue;
            };
            *counts.entry(k.clone()).or_default() += 1;
            if assignment.kind() == "assignment"
                && let Some(right) = assignment.child_by_field_name("right")
                && right.kind() == "call"
            {
                assigned.insert(right.id(), k);
            }
        }
        for call in &calls {
            let at = line(*call);
            if let Some((library, name)) = self.web_constructor(*call) {
                let (needs_mount, prefix, _) = shape(library, &name);
                let args = Args::read(*call, self.source);
                let own = prefix.and_then(|(keyword, index)| {
                    let node = match index {
                        Some(i) => args.get(i, keyword),
                        None => args.keyword(keyword),
                    };
                    self.piece(node).map(|p| (keyword, p))
                });
                let (k, display) = match assigned.get(&call.id()) {
                    Some(k) => (k.clone(), super::shown(k).to_string()),
                    None => (format!("#{}", call.id()), format!("{name}(...)")),
                };
                let assignments = counts.get(&k).copied().unwrap_or(1);
                let constructors = self.mounts.containers.get(&k).map_or(0, |c| c.constructors) + 1;
                self.mounts.constructors.insert(call.id(), k.clone());
                self.mounts.containers.insert(
                    k,
                    Container {
                        library,
                        needs_mount,
                        own,
                        name: display,
                        line: at,
                        assignments,
                        constructors,
                        pseudo: false,
                    },
                );
            } else if self.is_mount(*call) {
                let path = Args::read(*call, self.source).get(0, "path");
                let shown = path.map_or_else(String::new, |p| clip(self.text(p)));
                let k = format!("#{}", call.id());
                self.mounts.constructors.insert(call.id(), k.clone());
                self.mounts.containers.insert(
                    k,
                    Container {
                        library: "starlette",
                        needs_mount: true,
                        own: None,
                        name: format!("Mount({shown})"),
                        line: at,
                        assignments: 1,
                        constructors: 1,
                        pseudo: false,
                    },
                );
            }
        }
        // Les montages et les routes rattachées par la syntaxe.
        for call in &calls {
            if let Some(k) = self.mounts.constructors.get(&call.id()).cloned() {
                if self.is_mount(*call) {
                    self.read_mount_call(*call, &k);
                } else if let Some((library, name)) = self.web_constructor(*call) {
                    self.read_constructor_routes(*call, &k, library, &name);
                }
            }
            if let Some((receiver, method)) = method_call(*call, self.source) {
                self.read_mount_method(*call, receiver, &method);
            }
        }
        let keys: Vec<String> = self.mounts.containers.keys().cloned().collect();
        for k in keys {
            self.mounts.resolve(&k);
        }
    }

    /// `Starlette(routes=[...])`, `Router(routes=[...])`, `FastAPI(routes=[...])`.
    fn read_constructor_routes(&mut self, call: Node<'t>, k: &str, library: &str, name: &str) {
        let (_, _, routes) = shape(library, name);
        let Some((keyword, index)) = routes else {
            return;
        };
        let args = Args::read(call, self.source);
        let node = match index {
            Some(i) => args.get(i, keyword),
            None => args.keyword(keyword),
        };
        let Some(node) = node else {
            return;
        };
        if name == "APIRouter" {
            // Les routes passées au constructeur n'ont pas le préfixe du routeur, mais prennent
            // celui de `include_router`: leur place ne se lit pas.
            let place = self
                .mounts
                .pseudo(&format!("{name}(routes=...)"), line(call));
            self.read_route_list(node, &place, false);
            return;
        }
        self.read_route_list(node, k, false);
    }

    /// `Mount("/m", routes=[...])` ou `Mount("/m", app=sub)`.
    fn read_mount_call(&mut self, call: Node<'t>, k: &str) {
        let args = Args::read(call, self.source);
        let at = line(call);
        if let Some(routes) = args.get(2, "routes") {
            self.read_route_list(routes, k, true);
        }
        let Some(app) = args.get(1, "app") else {
            return;
        };
        match self.mount_key(app) {
            Some(child) => self.mounts.add_edge(
                child,
                Edge {
                    parent: k.to_string(),
                    at: None,
                    join: Join::Same,
                    line: at,
                },
            ),
            None => {
                let name = self
                    .mounts
                    .containers
                    .get(k)
                    .map_or_else(String::new, |c| c.name.clone());
                self.mounts.sites.push((
                    at,
                    format!(
                        "routes of {}, which are not read here, are mounted under a prefix ({name}); {TAIL}",
                        clip(self.text(app))
                    ),
                ));
            }
        }
    }

    /// Les éléments d'une liste de routes rattachés au conteneur `k`: `Route` et `web.get` en
    /// deviennent membres, un `Mount` y est monté. Une liste qu'on ne lit pas entière laisse un
    /// site quand elle est sous un préfixe.
    fn read_route_list(&mut self, node: Node<'t>, k: &str, prefixed: bool) {
        let (items, whole) = self.list_items(node);
        if !whole && prefixed {
            self.mounts.sites.push((
                line(node),
                format!(
                    "routes mounted under a prefix are given by {}, which is not a literal list; {TAIL}",
                    clip(self.text(node))
                ),
            ));
        }
        for item in items {
            let item = self.through_name(item);
            if item.kind() != "call" {
                continue;
            }
            if self.is_member_route(item) {
                let members = self.mounts.members.entry(item.id()).or_default();
                if !members.iter().any(|m| m == k) && members.len() < MAX_PREFIXES {
                    members.push(k.to_string());
                }
            } else if self.is_mount(item) {
                let path = Args::read(item, self.source).get(0, "path");
                let piece = self
                    .piece(path)
                    .unwrap_or_else(|| Piece::Computed(String::from("None")));
                self.mounts.add_edge(
                    format!("#{}", item.id()),
                    Edge {
                        parent: k.to_string(),
                        at: Some(("path", piece)),
                        join: Join::Mount,
                        line: line(item),
                    },
                );
            }
        }
    }

    /// Un nom affecté une seule fois au niveau du module à un appel: cet appel (`m = Mount(...)`
    /// puis `routes=[m]`).
    fn through_name(&self, node: Node<'t>) -> Node<'t> {
        if node.kind() != "identifier" {
            return node;
        }
        match self.module_assignments(self.text(node))[..] {
            [(right, true)] if right.kind() == "call" => right,
            _ => node,
        }
    }

    /// Les affectations d'un nom au niveau du module: la valeur, et si c'est une affectation
    /// simple (`=`, pas `+=`).
    fn module_assignments(&self, name: &str) -> Vec<(Node<'t>, bool)> {
        named_children(self.root)
            .into_iter()
            .filter(|s| s.kind() == "expression_statement")
            .filter_map(|s| {
                named_children(s)
                    .into_iter()
                    .find(|n| matches!(n.kind(), "assignment" | "augmented_assignment"))
            })
            .filter(|a| {
                a.child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && self.text(l) == name)
            })
            .filter_map(|a| {
                a.child_by_field_name("right")
                    .map(|r| (r, a.kind() == "assignment"))
            })
            .collect()
    }

    /// Les éléments d'une liste littérale, ou des listes affectées à un nom au niveau du module;
    /// `false` quand une partie ne se lit pas.
    fn list_items(&self, node: Node<'t>) -> (Vec<Node<'t>>, bool) {
        let literal = |list: Node<'t>| -> Vec<Node<'t>> {
            named_children(list)
                .into_iter()
                .filter(|n| n.kind() != "comment")
                .take(MAX_ITEMS)
                .collect()
        };
        match node.kind() {
            "list" | "tuple" => (literal(node), true),
            "identifier" => {
                let assigned = self.module_assignments(self.text(node));
                let mut items = Vec::new();
                let mut whole = !assigned.is_empty();
                for (right, _) in assigned {
                    if matches!(right.kind(), "list" | "tuple") {
                        items.extend(literal(right));
                    } else {
                        whole = false;
                    }
                }
                (items, whole)
            }
            _ => (Vec::new(), false),
        }
    }

    /// `register_blueprint`, `include_router`, `mount`, `add_subapp`, `add_routes`.
    fn read_mount_method(&mut self, call: Node<'t>, receiver: Node<'t>, method: &str) {
        let parent = self.mount_key(receiver);
        let library = parent
            .as_ref()
            .and_then(|k| self.mounts.containers.get(k))
            .map(|c| c.library);
        // Un receveur que le fichier ne construit pas compte pour le framework importé.
        let fits = |l: &str, modules: &[&str]| match library {
            Some(found) => found == l,
            None => modules.iter().any(|m| self.imports.has(m)),
        };
        let args = Args::read(call, self.source);
        let at = line(call);
        let (child, prefix, keyword, join) = match method {
            "register_blueprint" if fits("flask", &["flask", "quart"]) => (
                args.get(0, "blueprint"),
                args.keyword("url_prefix"),
                "url_prefix",
                Join::Flask,
            ),
            "include_router" if fits("fastapi", &["fastapi"]) => (
                args.get(0, "router"),
                args.keyword("prefix"),
                "prefix",
                Join::Include,
            ),
            "mount" if matches!(library, Some("starlette" | "fastapi")) => {
                (args.get(1, "app"), args.get(0, "path"), "path", Join::Mount)
            }
            "add_subapp" if fits("aiohttp", &["aiohttp"]) => (
                args.get(1, "subapp"),
                args.get(0, "prefix"),
                "prefix",
                Join::Subapp,
            ),
            "add_routes" if fits("aiohttp", &["aiohttp"]) => {
                let Some(routes) = args.get(0, "routes") else {
                    return;
                };
                let parent = self.parent_key(parent, receiver, at);
                match self.mount_key(routes) {
                    Some(table) => self.mounts.add_edge(
                        table,
                        Edge {
                            parent,
                            at: None,
                            join: Join::Same,
                            line: at,
                        },
                    ),
                    None => self.read_route_list(routes, &parent, false),
                }
                return;
            }
            _ => return,
        };
        let Some(child) = child else {
            return;
        };
        let piece = self.piece(prefix);
        match self.mount_key(child) {
            Some(child) => {
                let parent = self.parent_key(parent, receiver, at);
                self.mounts.add_edge(
                    child,
                    Edge {
                        parent,
                        at: piece.map(|p| (keyword, p)),
                        join,
                        line: at,
                    },
                );
            }
            None => {
                // Un enfant qu'on ne lit pas ici (importé, `StaticFiles(...)`): ses routes se
                // lisent ailleurs, sans le préfixe écrit ici.
                let shown = match &piece {
                    Some(Piece::Literal(s)) if s.is_empty() => return,
                    Some(Piece::Literal(s)) => format!("{keyword} \"{s}\""),
                    Some(Piece::Computed(t)) => format!("{keyword}={t}"),
                    None => return,
                };
                self.mounts.sites.push((
                    at,
                    format!(
                        "routes of {}, which are not read here, are mounted under a prefix ({shown}); {TAIL}",
                        clip(self.text(child))
                    ),
                ));
            }
        }
    }

    /// La clé du parent d'un montage: le conteneur, ou un receveur que le fichier ne construit
    /// pas.
    fn parent_key(&mut self, parent: Option<String>, receiver: Node<'t>, at: u32) -> String {
        match parent {
            Some(k) => k,
            None => {
                let name = key(receiver, self.source).unwrap_or_else(|| clip(self.text(receiver)));
                self.mounts.pseudo(&name, at)
            }
        }
    }
}
