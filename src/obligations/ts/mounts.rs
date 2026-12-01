//! Les préfixes de montage lus dans le même fichier: `app.use("/api", router)` d'express,
//! `new Router({ prefix })` et `router.use("/x", r.routes())` de koa-router, `register(plugin,
//! { prefix })` de fastify, `basePath` et `route("/x", sub)` de hono.
//!
//! Les routes ne sont listées qu'une fois tout le fichier lu: l'ordre des instructions ne compte
//! pas. Une route posée sur un objet créé ici (une application, un routeur, un greffon écrit sur
//! place) remonte ses montages jusqu'à une application et prend le chemin composé selon la règle
//! de son framework. Un montage qu'on ne sait pas suivre (préfixe calculé, parent inconnu,
//! enfant venu d'ailleurs, chemin qu'on ne sait pas composer) garde son site, et la route garde
//! son chemin relatif, marqué comme tel.

use std::collections::{BTreeSet, HashMap};

use oxc_span::Span;

use super::{Collector, MAX_DEPTH};
use crate::obligations::Family;
use crate::obligations::surface::Found;

/// Le détail d'une route dont le chemin est relatif à un préfixe qu'on n'a pas lu.
pub(super) const RELATIVE: &str = "relative to a mount prefix that was not read";
/// Le détail d'une route posée sur un objet dont on ne connaît pas l'origine.
pub(super) const UNKNOWN_RECEIVER: &str = "receiver of unknown origin";

/// Au-delà de cette profondeur de montages, le chemin reste relatif.
const MAX_MOUNTS: usize = 64;

/// La clé d'une expression: son début et sa fin, pour que `new Hono()` et
/// `new Hono().basePath("/api")`, qui commencent au même endroit, restent distincts.
pub(super) fn key(span: Span) -> u64 {
    (u64::from(span.start) << 32) | u64::from(span.end)
}

/// Le framework d'un objet créé ici, qui fixe la façon de joindre un préfixe et un chemin.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Kit {
    Express,
    Koa,
    Fastify,
    Hono,
}

/// Une application est une racine: non montée, ses chemins sont absolus. Un routeur non monté
/// ici l'est peut-être ailleurs.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    App,
    Router,
}

/// Le préfixe propre d'un objet (`new Router({ prefix })`, `basePath("/api")`).
#[derive(Clone)]
pub(super) enum Own {
    None,
    Prefix(String),
    /// Un préfixe qu'on ne lit pas (calculé, options étalées).
    Unread,
}

pub(super) struct Node {
    pub kit: Kit,
    pub role: Role,
    pub own: Own,
}

/// Ce qu'une expression désigne pour les montages, jugé une fois le fichier lu.
#[derive(Clone, PartialEq, Eq, Debug)]
pub(super) enum Foot {
    /// L'expression de cette clé (`key`): un objet créé ici s'il y en a un.
    Expr(u64),
    /// Un nom, lu à cette position.
    Name(String, u32),
    /// Prouvé hors routeur: une fonction, un middleware d'un paquet.
    NotRouter,
    Unknown,
}

pub(super) struct Mount {
    /// Ce qui est monté (les arguments après le préfixe).
    pub children: Vec<Foot>,
    /// L'objet sur lequel on monte.
    pub parent: Foot,
    /// Les préfixes littéraux (`""` sans préfixe); `None` s'il est calculé.
    pub prefixes: Option<Vec<String>>,
    /// La règle de jonction; `None`: celle du parent.
    pub join: Option<Kit>,
    /// Le site que le montage laisse s'il n'est pas résolu: (ligne, raison).
    pub site: Option<(u32, String)>,
    /// Le site reste quoi qu'il arrive (préfixe propre illisible).
    pub forced: bool,
}

/// Une route lue, listée à la fin.
pub(super) struct Pending {
    pub verb: String,
    pub path: String,
    pub line: u32,
    pub handler: Option<String>,
    pub foot: Foot,
    /// L'objet de l'appel est d'origine inconnue.
    pub unknown: bool,
}

/// Un greffon fastify écrit sur place: son paramètre désigne l'instance du greffon dans le
/// corps de la fonction.
pub(super) struct Plugin {
    pub param: String,
    /// La clé du greffon parmi les objets créés ici.
    pub node: u64,
    pub start: u32,
    pub end: u32,
}

#[derive(Default)]
pub(super) struct Mounts {
    pub nodes: HashMap<u64, Node>,
    /// `const x = <expr>` et `x = <expr>`: les noms et ce qu'ils reçoivent.
    pub vars: Vec<(String, Foot)>,
    pub mounts: Vec<Mount>,
    pub routes: Vec<Pending>,
    pub plugins: Vec<Plugin>,
    /// L'objet de l'appel de routage en cours de lecture, et s'il est d'origine inconnue.
    pub current: Option<(Foot, bool)>,
    /// `router.prefix(x)` de koa-router: (routeur, préfixe littéral, ligne).
    pub prefix_calls: Vec<(Foot, Option<String>, u32)>,
}

/// Joint un préfixe littéral et un chemin selon la règle du framework; `None` si on ne sait pas
/// composer (un chemin `*` sous express, koa-router ou fastify).
fn join(kit: Kit, prefix: &str, path: &str) -> Option<String> {
    if prefix.is_empty() {
        return Some(path.to_string());
    }
    match kit {
        // `router` de pillarjs retire le préfixe (sans sa barre finale) de l'URL.
        Kit::Express => {
            if path.starts_with('*') {
                return None;
            }
            let base = prefix.trim_end_matches('/');
            Some(if base.is_empty() {
                path.to_string()
            } else if path == "/" {
                base.to_string()
            } else {
                format!("{base}{path}")
            })
        }
        // `Layer#setPrefix` de @koa/router: `/` seul devient le préfixe, sinon concaténation.
        Kit::Koa => {
            if path.starts_with('*') {
                return None;
            }
            Some(if path == "/" {
                prefix.to_string()
            } else {
                format!("{prefix}{path}")
            })
        }
        Kit::Fastify => {
            if path.starts_with('*') {
                return None;
            }
            Some(fastify_path(std::iter::once(prefix), path))
        }
        Kit::Hono => Some(merge_path(prefix, path)),
    }
}

/// `mergePath` de hono (`src/utils/url.ts`).
fn merge_path(base: &str, sub: &str) -> String {
    let lead = if base.starts_with('/') { "" } else { "/" };
    let tail = if sub == "/" {
        String::new()
    } else {
        let slash = if base.ends_with('/') { "" } else { "/" };
        format!("{slash}{}", sub.strip_prefix('/').unwrap_or(sub))
    };
    format!("{lead}{base}{tail}")
}

/// Le chemin qu'une route `path` reçoit sous les préfixes de greffons `prefixes`, du plus
/// extérieur au plus intérieur. fastify compose d'abord les préfixes (`buildRoutePrefix`,
/// `lib/plugin-override.js`): un préfixe vide ne change rien, une seule barre à la jonction, et
/// un préfixe sans barre initiale en reçoit une (`prefix: 'v1'` sert `/v1/b`). La route se joint
/// ensuite une seule fois (`lib/route.js`): `/` seul devient le préfixe, une seule barre à la
/// jonction. Joindre niveau par niveau perdrait la barre finale de `/v1` + `/` + `/`, que fastify
/// sert sous `/v1/`.
fn fastify_path<'a>(prefixes: impl Iterator<Item = &'a str>, path: &str) -> String {
    let mut prefix = String::new();
    for plugin in prefixes {
        if prefix.ends_with('/') {
            prefix.push_str(plugin.strip_prefix('/').unwrap_or(plugin));
        } else {
            if !plugin.is_empty() && !plugin.starts_with('/') {
                prefix.push('/');
            }
            prefix.push_str(plugin);
        }
    }
    if path == "/" && !prefix.is_empty() {
        prefix
    } else if prefix.ends_with('/') && path.starts_with('/') {
        format!("{prefix}{}", &path[1..])
    } else {
        format!("{prefix}{path}")
    }
}

/// Un chemin en cours de composition, de la route vers l'application.
#[derive(Clone)]
struct Trail {
    /// Le chemin, déjà composé pour les frameworks qui joignent niveau par niveau.
    path: String,
    /// fastify: les préfixes non vides des greffons traversés, du plus intérieur au plus
    /// extérieur. Ils ne se joignent au chemin qu'une fois tous lus (`fastify_path`).
    plugins: Vec<String>,
}

impl Trail {
    fn new(path: String) -> Self {
        Self {
            path,
            plugins: Vec::new(),
        }
    }

    /// Le chemin tel qu'on le connaît à ce niveau.
    fn render(&self) -> String {
        if self.plugins.is_empty() {
            self.path.clone()
        } else {
            fastify_path(self.plugins.iter().rev().map(String::as_str), &self.path)
        }
    }

    /// Le même chemin, monté sous `prefix`; `None` si on ne sait pas composer.
    fn under(&self, kit: Kit, prefix: &str) -> Option<Self> {
        if kit != Kit::Fastify {
            return join(kit, prefix, &self.render()).map(Self::new);
        }
        if prefix.is_empty() {
            return Some(self.clone());
        }
        if self.path.starts_with('*') {
            return None;
        }
        // Un préfixe qui finit par `/` au-dessus d'un préfixe sans barre initiale: fastify 4
        // sert `/v1//x`, fastify 5 `/v1/x`. On ne tranche pas entre les deux.
        if prefix.ends_with('/') && self.plugins.last().is_some_and(|p| !p.starts_with('/')) {
            return None;
        }
        let mut plugins = self.plugins.clone();
        plugins.push(prefix.to_string());
        Some(Self {
            path: self.path.clone(),
            plugins,
        })
    }
}

impl Collector {
    /// L'objet créé ici que `foot` désigne.
    fn mount_node(&self, foot: &Foot, depth: usize) -> Option<u64> {
        if depth > MAX_DEPTH {
            return None;
        }
        match foot {
            Foot::Expr(start) => self.mounts.nodes.contains_key(start).then_some(*start),
            Foot::Name(name, at) => {
                // Le paramètre d'un greffon écrit sur place, le plus interne.
                let plugins: Vec<&Plugin> = self
                    .mounts
                    .plugins
                    .iter()
                    .filter(|p| p.param == *name)
                    .collect();
                if let Some(plugin) = plugins
                    .iter()
                    .filter(|p| p.start <= *at && *at < p.end)
                    .min_by_key(|p| p.end - p.start)
                {
                    // Un autre lien du même nom peut le masquer: sans portées, on ne suit pas.
                    let others = self.bindings.count(name) as usize > plugins.len();
                    return (!others).then_some(plugin.node);
                }
                if self.bindings.is_ambiguous(name) {
                    return None;
                }
                let mut values = self.mounts.vars.iter().filter(|(n, _)| n == name);
                match (values.next(), values.next()) {
                    (Some((_, value)), None) => self.mount_node(value, depth + 1),
                    _ => None,
                }
            }
            Foot::NotRouter | Foot::Unknown => None,
        }
    }

    /// Les chemins sous lesquels une route posée sur `node` est servie: (chemin, relatif).
    /// `broken`: les montages par lesquels un chemin n'a pas pu être composé. `cycle`: les
    /// montages tournent en rond (ou vont trop loin), aucun chemin composé n'est sûr.
    fn expand(
        &self,
        node: u64,
        trail: Trail,
        visited: &mut Vec<u64>,
        out: &mut BTreeSet<(String, bool)>,
        broken: &mut BTreeSet<usize>,
        cycle: &mut bool,
    ) {
        let Some(current) = self.mounts.nodes.get(&node) else {
            out.insert((trail.render(), true));
            return;
        };
        if visited.len() > MAX_MOUNTS || visited.contains(&node) {
            *cycle = true;
            return;
        }
        let trail = match &current.own {
            Own::None => trail,
            Own::Prefix(prefix) => match trail.under(current.kit, prefix) {
                Some(joined) => joined,
                None => {
                    out.insert((trail.render(), true));
                    return;
                }
            },
            Own::Unread => {
                out.insert((trail.render(), true));
                return;
            }
        };
        let ups: Vec<usize> = self
            .mounts
            .mounts
            .iter()
            .enumerate()
            .filter(|(_, m)| {
                m.children
                    .iter()
                    .any(|c| self.mount_node(c, 0) == Some(node))
            })
            .map(|(i, _)| i)
            .collect();
        if ups.is_empty() {
            out.insert((trail.render(), current.role == Role::Router));
            return;
        }
        visited.push(node);
        for index in ups {
            let mount = &self.mounts.mounts[index];
            let parent = self.mount_node(&mount.parent, 0).filter(|p| {
                self.mounts
                    .nodes
                    .get(p)
                    .is_some_and(|n| n.kit == current.kit)
            });
            match (parent, &mount.prefixes) {
                (Some(parent), Some(prefixes)) => {
                    for prefix in prefixes {
                        match trail.under(mount.join.unwrap_or(current.kit), prefix) {
                            Some(joined) => {
                                self.expand(parent, joined, visited, out, broken, cycle);
                            }
                            None => {
                                broken.insert(index);
                                out.insert((trail.render(), true));
                            }
                        }
                    }
                }
                _ => {
                    out.insert((trail.render(), true));
                }
            }
        }
        visited.pop();
    }

    /// Le montage est-il entièrement suivi (préfixes littéraux, parent et enfants créés ici)?
    fn mount_resolved(&self, mount: &Mount) -> bool {
        let Some(parent) = self.mount_node(&mount.parent, 0) else {
            return false;
        };
        let Some(kit) = self.mounts.nodes.get(&parent).map(|n| n.kit) else {
            return false;
        };
        let mut routers = 0;
        for child in &mount.children {
            match child {
                Foot::NotRouter => {}
                other => match self.mount_node(other, 0) {
                    Some(node) if self.mounts.nodes.get(&node).is_some_and(|n| n.kit == kit) => {
                        routers += 1;
                    }
                    _ => return false,
                },
            }
        }
        !mount.forced && mount.prefixes.is_some() && routers > 0
    }

    /// `router.prefix("/api")` de koa-router: un seul appel littéral sur un routeur créé ici sans
    /// préfixe devient son préfixe propre (sans barre finale, comme `Router#prefix`). Tout autre
    /// cas rend le préfixe du routeur illisible et laisse un site.
    fn apply_prefix_calls(&mut self) {
        let calls = std::mem::take(&mut self.mounts.prefix_calls);
        let targets: Vec<Option<u64>> = calls
            .iter()
            .map(|(f, _, _)| self.mount_node(f, 0))
            .collect();
        for (index, (_, prefix, line)) in calls.iter().enumerate() {
            let target = targets[index];
            let alone = targets.iter().filter(|t| **t == target).count() == 1;
            let node = target.and_then(|t| self.mounts.nodes.get_mut(&t).map(|n| (t, n)));
            match (node, prefix) {
                (Some((_, node)), Some(prefix))
                    if alone
                        && node.kit == Kit::Koa
                        && node.role == Role::Router
                        && matches!(node.own, Own::None) =>
                {
                    let trimmed = prefix.trim_end_matches('/');
                    node.own = Own::Prefix(trimmed.to_string());
                }
                (node, prefix) => {
                    if let Some((_, node)) = node {
                        node.own = Own::Unread;
                    }
                    let reason = super::routes::prefix_reason(prefix.as_deref());
                    self.unresolved_at(Family::Route, *line, &reason);
                }
            }
        }
    }

    /// Liste les routes lues, avec leurs chemins composés, et les sites des montages qu'on n'a
    /// pas suivis.
    pub(super) fn emit_routes(&mut self) {
        self.apply_prefix_calls();
        let routes = std::mem::take(&mut self.mounts.routes);
        let mut broken = BTreeSet::new();
        let mut unknown = Vec::new();
        let mut cyclic = Vec::new();
        for route in &routes {
            let node = self.mount_node(&route.foot, 0);
            let paths = match node {
                Some(node) => {
                    let mut out = BTreeSet::new();
                    let mut cycle = false;
                    self.expand(
                        node,
                        Trail::new(route.path.clone()),
                        &mut Vec::new(),
                        &mut out,
                        &mut broken,
                        &mut cycle,
                    );
                    if cycle {
                        // Le chemin tel qu'écrit, relatif: un préfixe composé serait inventé.
                        out = BTreeSet::from([(route.path.clone(), true)]);
                        cyclic.push(route.line);
                    }
                    // Un chemin servi à la fois sous une racine et relativement: relatif.
                    let relative: BTreeSet<&String> =
                        out.iter().filter(|(_, r)| *r).map(|(p, _)| p).collect();
                    out.iter()
                        .filter(|(p, r)| *r || !relative.contains(p))
                        .cloned()
                        .collect::<Vec<_>>()
                }
                None => vec![(route.path.clone(), false)],
            };
            let unknown_origin = node.is_none() && route.unknown;
            if unknown_origin {
                unknown.push(route.line);
            }
            for (path, relative) in paths {
                let notes: Vec<&str> = route
                    .handler
                    .as_deref()
                    .into_iter()
                    .chain(relative.then_some(RELATIVE))
                    .chain(unknown_origin.then_some(UNKNOWN_RECEIVER))
                    .collect();
                let detail = (!notes.is_empty()).then(|| notes.join("; "));
                self.out.found.push(Found {
                    family: Family::Route,
                    name: format!("{} {path}", route.verb),
                    line: route.line,
                    scope: None,
                    detail,
                });
            }
        }
        if let Some(first) = unknown.iter().min() {
            let reason = format!(
                "{} route(s) declared on an object whose origin is not known; they may not be routes",
                unknown.len()
            );
            self.unresolved_at(Family::Route, *first, &reason);
        }
        // Un cycle ne casse aucun montage en particulier: sans ce site, la famille resterait
        // énumérée alors que des chemins listés sont relatifs.
        if let Some(first) = cyclic.iter().min() {
            let reason = format!(
                "{} route(s) sit under mounts that form a cycle or nest too deeply; listed paths under them are relative",
                cyclic.len()
            );
            self.unresolved_at(Family::Route, *first, &reason);
        }
        let sites: Vec<(u32, String)> = self
            .mounts
            .mounts
            .iter()
            .enumerate()
            .filter(|(i, m)| broken.contains(i) || !self.mount_resolved(m))
            .filter_map(|(_, m)| m.site.clone())
            .collect();
        for (line, reason) in sites {
            self.unresolved_at(Family::Route, line, &reason);
        }
    }
}

#[cfg(test)]
mod join_tests {
    use super::{Kit, Trail, fastify_path, join, merge_path};

    #[test]
    fn each_framework_joins_its_own_way() {
        assert_eq!(
            join(Kit::Express, "/api", "/users").as_deref(),
            Some("/api/users")
        );
        assert_eq!(
            join(Kit::Express, "/api/", "/users").as_deref(),
            Some("/api/users")
        );
        assert_eq!(join(Kit::Express, "/api", "/").as_deref(), Some("/api"));
        assert_eq!(join(Kit::Express, "/api", "*"), None);
        assert_eq!(join(Kit::Koa, "/api", "/").as_deref(), Some("/api"));
        assert_eq!(join(Kit::Koa, "/api/", "/x").as_deref(), Some("/api//x"));
        assert_eq!(join(Kit::Fastify, "/v1", "/").as_deref(), Some("/v1"));
        assert_eq!(join(Kit::Fastify, "/v1/", "/b").as_deref(), Some("/v1/b"));
        assert_eq!(join(Kit::Fastify, "/v1", "*"), None);
        assert_eq!(join(Kit::Fastify, "v1", "/b").as_deref(), Some("/v1/b"));
        assert_eq!(join(Kit::Fastify, "v1", "/").as_deref(), Some("/v1"));
        assert_eq!(join(Kit::Fastify, "", "/").as_deref(), Some("/"));
        assert_eq!(join(Kit::Hono, "/books", "/").as_deref(), Some("/books"));
        assert_eq!(join(Kit::Hono, "/api", "*").as_deref(), Some("/api/*"));
        assert_eq!(merge_path("api", "x"), "/api/x");
        assert_eq!(merge_path("/api/", "/x"), "/api/x");
        assert_eq!(join(Kit::Koa, "", "/x").as_deref(), Some("/x"));
    }
    /// Le chemin d'une route sous des greffons fastify, donnés de l'intérieur vers l'extérieur.
    fn nested(path: &str, inner_to_outer: &[&str]) -> Option<String> {
        let mut trail = Trail::new(path.to_string());
        for prefix in inner_to_outer {
            trail = trail.under(Kit::Fastify, prefix)?;
        }
        Some(trail.render())
    }

    #[test]
    fn fastify_composes_plugin_prefixes_before_joining_the_route() {
        assert_eq!(nested("/c", &["x", "v1"]).as_deref(), Some("/v1/x/c"));
        assert_eq!(nested("/c", &["/x", "/v1"]).as_deref(), Some("/v1/x/c"));
        assert_eq!(nested("/c", &["/x", "/v1/"]).as_deref(), Some("/v1/x/c"));
        assert_eq!(nested("/c", &["/x/", "v1"]).as_deref(), Some("/v1/x/c"));
        // Un greffon intérieur sous `/`: la barre finale reste, fastify sert `/v1/` et non `/v1`.
        assert_eq!(nested("/", &["/", "v1"]).as_deref(), Some("/v1/"));
        assert_eq!(nested("/", &["/", "/v1"]).as_deref(), Some("/v1/"));
        assert_eq!(nested("/c", &["/", "/v1"]).as_deref(), Some("/v1/c"));
        assert_eq!(nested("/", &["x", "v1"]).as_deref(), Some("/v1/x"));
        // Un greffon sans préfixe ne change rien, où qu'il soit.
        assert_eq!(
            nested("/c", &["", "x", "", "v1", ""]).as_deref(),
            Some("/v1/x/c")
        );
        assert_eq!(nested("/", &["", ""]).as_deref(), Some("/"));
        assert_eq!(nested("/", &["/"]).as_deref(), Some("/"));
        // fastify 4 et 5 ne joignent pas `/v1/` et `x` de la même façon: on ne compose pas.
        assert_eq!(nested("/c", &["x", "/v1/"]), None);
        assert_eq!(nested("/c", &["x/", "/"]), None);
        assert_eq!(nested("/c", &["x", "", "v1/"]), None);
        assert_eq!(nested("*", &["v1"]), None);
        assert_eq!(nested("*", &[""]).as_deref(), Some("*"));
        assert_eq!(fastify_path(["/a/", "/b"].into_iter(), "/c"), "/a/b/c");
    }
}
