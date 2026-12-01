//! Les routes et le port, liés aux cas HTTP.
//!
//! Un cas est une méthode, un chemin sans requête et un statut de réponse. Une route n'est liée
//! que lorsqu'elle est la seule à pouvoir répondre à la requête: les frameworks départagent deux
//! routes qui conviennent par ordre de déclaration (express, FastAPI) ou par spécificité (flask),
//! et un chemin lu ne dit pas lequel s'applique. Les règles, telles qu'elles sont:
//!
//! - Seule une réponse 2xx compte: une 3xx, une 4xx ou une 5xx peut venir d'un autre gestionnaire
//!   (un middleware, un 404 par défaut). Les cas écartés pour cette raison sont cités en note.
//! - Le lien est strict (même casse, même barre finale), mais la concurrence se juge largement:
//!   les frameworks ignorent souvent la casse et la barre finale, donc une autre route qui
//!   conviendrait ainsi empêche de lier. Sont aussi des concurrentes la route relative à un préfixe
//!   non lu, `USE`, une forme non évaluable.
//! - Si le registre compte des sites de routes non lus, une route à paramètre n'est jamais liée
//!   automatiquement: un de ces sites peut répondre à la requête. Une route entièrement littérale
//!   reste liable.
//! - `WEBSOCKET` et voisines ne répondent pas à une requête HTTP ordinaire: elles ne lient rien.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::LazyLock;

use regex::Regex;

use crate::app::Config;
use crate::http::RecordedRequest;
use crate::obligations::{Family, Ledger, Obligation};

use super::{Verdict, cite};

/// Les méthodes qui conviennent à toute requête.
const ALL_METHODS: [&str; 4] = ["ALL", "ANY", "USE", "*"];
/// Le détail d'une route déclarée sous un préfixe de montage que l'on n'a pas lu.
const RELATIVE: &str = "relative to a mount prefix";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Seg {
    Literal(String),
    /// Un paramètre simple: il prend un segment non vide qui satisfait le convertisseur.
    Param(Conv),
    /// Une forme que la règle ne sait pas évaluer: elle peut convenir à n'importe quel segment.
    Wild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Conv {
    Any,
    Int,
    Slug,
    Uuid,
    Float,
}

#[derive(Debug)]
struct Route {
    id: String,
    method: String,
    segs: Vec<Seg>,
    /// Le chemin convient aussi à ce qui le prolonge (joker final, `USE`).
    tail: bool,
    /// Pourquoi la route ne se lie jamais automatiquement, quand c'est le cas.
    unlinkable: Option<String>,
    /// La méthode `WEBSOCKET` ou voisine: ne répond pas à une requête HTTP ordinaire.
    ignored: bool,
}

#[derive(PartialEq, Eq)]
enum Fit {
    No,
    /// La route répond à coup sûr.
    Yes,
    /// Elle pourrait répondre (une forme non évaluée).
    Maybe,
}

pub(super) struct Index {
    routes: Vec<Route>,
    /// Combien de sites de routes le registre n'a pas pu lire.
    unread: usize,
    links: BTreeMap<String, BTreeSet<String>>,
    ambiguous: BTreeMap<String, BTreeSet<String>>,
    /// Les cas qui auraient lié la route sans les sites non lus.
    blocked: BTreeMap<String, BTreeSet<String>>,
    /// Les cas écartés parce que leur réponse n'est pas 2xx, par route qui aurait pu les recevoir.
    discarded: BTreeMap<String, BTreeSet<String>>,
    requests: Vec<String>,
    port: Result<(), String>,
    /// Pourquoi le registre ne permet pas d'expliquer une requête qui n'a pas de cas (aucune
    /// raison: il le permet).
    closed: Option<String>,
}

static PARAM_COLON: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r":([A-Za-z_]\w*)\??").expect("valid regex"));
static PARAM_ANGLE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"<(?:[A-Za-z_]\w*:)?([A-Za-z_]\w*)>").expect("valid regex"));
static PARAM_BRACE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\{([A-Za-z_]\w*)(?::[^}]*)?\}").expect("valid regex"));

impl Index {
    pub fn new(ledger: &Ledger, requests: &[RecordedRequest], config: Option<&Config>) -> Self {
        let routes: Vec<Route> = ledger
            .obligations
            .iter()
            .filter(|o| o.family == Family::Route)
            .map(route_of)
            .collect();
        let unread = ledger
            .unresolved
            .iter()
            .filter(|u| u.family == Family::Route)
            .count();
        let mut index = Self::from_routes(routes, unread, requests, config);
        index.closed = closed_reason(ledger, unread);
        index
    }

    fn from_routes(
        routes: Vec<Route>,
        unread: usize,
        requests: &[RecordedRequest],
        config: Option<&Config>,
    ) -> Self {
        let mut links: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut ambiguous: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut blocked: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        let mut discarded: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        for request in requests {
            let reference = format!("http:{}", request.name);
            let placed = place(
                &routes,
                unread,
                &request.method,
                &request.path,
                request.status,
            );
            let (target, ids) = match placed {
                Placement::Skipped => continue,
                Placement::Discarded(ids) => (&mut discarded, ids),
                Placement::Linked(id) => (&mut links, vec![id]),
                Placement::Blocked(id) => (&mut blocked, vec![id]),
                Placement::Ambiguous(ids) => (&mut ambiguous, ids),
            };
            for id in ids {
                target.entry(id).or_default().insert(reference.clone());
            }
        }
        Self {
            closed: None,
            routes,
            unread,
            links,
            ambiguous,
            blocked,
            discarded,
            requests: requests
                .iter()
                .map(|r| format!("http:{}", r.name))
                .collect(),
            port: port_facts(requests, config),
        }
    }

    pub fn route(&self, o: &Obligation) -> Verdict {
        let candidate = Some(route_candidate(o));
        let Some(route) = self.routes.iter().find(|r| r.id == o.id) else {
            return Verdict::uncovered("not a route the ledger lists", candidate);
        };
        if let Some(why) = &route.unlinkable {
            return Verdict::uncovered(format!("{why}: bind a case"), candidate);
        }
        if let Some(cases) = self.links.get(&route.id) {
            return Verdict::matched("http-route", cases.clone());
        }
        let note = if self.requests.is_empty() {
            "no recorded HTTP case".to_string()
        } else if let Some(cases) = self.blocked.get(&route.id) {
            format!(
                "{} route sites were not read; one of them may answer this request ({}): bind the case explicitly",
                self.unread,
                cite(cases)
            )
        } else if let Some(cases) = self.ambiguous.get(&route.id) {
            format!(
                "{} also fit another route (or one the rule cannot evaluate): bind a case",
                cite(cases)
            )
        } else if let Some(cases) = self.discarded.get(&route.id) {
            format!(
                "no recorded request answered by `{}` with a 2xx response; not counted for their status: {}",
                o.name,
                cite(cases)
            )
        } else {
            format!(
                "no recorded request answered by `{}` with a 2xx response",
                o.name
            )
        };
        Verdict::uncovered(note, candidate)
    }

    /// Le registre explique-t-il une requête qu'aucun cas n'enregistre? `Ok(route)` seulement si la
    /// règle ci-dessus la lie à une route, comme elle lierait un cas qui répond 200; sinon la
    /// raison. Écrit refus d'abord: un registre ouvert, un site non lu, une route concurrente ou
    /// non évaluable n'expliquent rien. `target` peut porter une requête (`?a=1`).
    pub fn explains(&self, method: &str, target: &str) -> Result<String, String> {
        if let Some(why) = &self.closed {
            return Err(why.clone());
        }
        if self.unread > 0 {
            return Err(format!("{} route sites were not read", self.unread));
        }
        let path = target.split(['?', '#']).next().unwrap_or_default();
        match place(&self.routes, self.unread, method, path, 200) {
            Placement::Linked(id) => Ok(id),
            Placement::Blocked(_) => Err("a route site was not read".to_string()),
            Placement::Ambiguous(_) => {
                Err("no single route answers it (or one the rule cannot evaluate may)".to_string())
            }
            Placement::Skipped | Placement::Discarded(_) => {
                Err("the path is not one the rule can read".to_string())
            }
        }
    }

    /// `env:PORT`: la variable qui choisit le port d'écoute, que chaque démarrage du serveur donne.
    pub fn port(&self, o: &Obligation) -> Verdict {
        let candidate = Some(serde_json::json!({ "method": "GET", "path": "/" }).to_string());
        match &self.port {
            Ok(()) => Verdict::matched("http-port", self.requests.iter().cloned().collect()),
            Err(why) => Verdict::uncovered(format!("{}: {why}", o.name), candidate),
        }
    }
}

/// Pourquoi la famille des routes ne permet pas d'expliquer une requête: absente du registre,
/// ouverte (`partial`, `unknown`) ou avec un site non lu. `None`: elle le permet.
fn closed_reason(ledger: &Ledger, unread: usize) -> Option<String> {
    match ledger.families.iter().find(|f| f.family == Family::Route) {
        None => Some("the ledger has no route family".to_string()),
        Some(f) if f.completeness.is_open() => {
            Some(format!("the route family is {}", f.completeness.label()))
        }
        Some(_) if unread > 0 => Some(format!("{unread} route sites were not read")),
        Some(_) => None,
    }
}

/// Le port est choisi par `PORT` quand des cas HTTP existent, que le démarrage prend un port libre
/// (`http.port` absent) et que la commande ne le reçoit pas par `{port}`.
fn port_facts(requests: &[RecordedRequest], config: Option<&Config>) -> Result<(), String> {
    if requests.is_empty() {
        return Err("no recorded HTTP case".to_string());
    }
    let Some(config) = config else {
        return Err("no readable rust/app-cases/rust-anything.json".to_string());
    };
    let Some(http) = &config.http else {
        return Err("the recording has no `http` section".to_string());
    };
    if http.port.is_some() {
        return Err(
            "the recording fixes the port (`http.port`), so PORT does not choose it".to_string(),
        );
    }
    if config
        .run
        .iter()
        .chain(&http.args)
        .any(|w| w.contains("{port}"))
    {
        return Err("the command receives the port as `{port}`, not through PORT".to_string());
    }
    Ok(())
}

/// Où la règle range une requête: la seule fonction qui juge une requête contre les routes, pour
/// les cas enregistrés et pour les lignes du journal des fallbacks.
enum Placement {
    /// Pas de chemin absolu: la requête n'est jugée contre rien.
    Skipped,
    /// Une réponse hors 2xx: les routes qui auraient pu la recevoir.
    Discarded(Vec<String>),
    /// La seule route qui y répond, sans réserve.
    Linked(String),
    /// La seule route, mais un site non lu peut aussi y répondre.
    Blocked(String),
    /// Plusieurs routes (ou une route et une concurrente): on ne sait pas laquelle.
    Ambiguous(Vec<String>),
}

fn place(routes: &[Route], unread: usize, method: &str, path: &str, status: u16) -> Placement {
    let Some(path) = path.strip_prefix('/') else {
        return Placement::Skipped;
    };
    let parts: Vec<&str> = path.split('/').collect();
    let method = method.to_ascii_uppercase();
    let candidates = routes
        .iter()
        .filter(|r| !r.ignored && method_fits(&r.method, &method));
    if !(200..300).contains(&status) {
        return Placement::Discarded(
            candidates
                .filter(|r| fit(r, &parts, false) != Fit::No)
                .map(|r| r.id.clone())
                .collect(),
        );
    }
    let broad = broad_parts(&parts);
    let mut exact: Vec<&Route> = Vec::new();
    let mut competitors = 0;
    for route in candidates {
        if fit(route, &parts, false) == Fit::Yes && route.unlinkable.is_none() {
            exact.push(route);
        }
        if fit(route, &broad, true) != Fit::No {
            competitors += 1;
        }
    }
    match exact.as_slice() {
        [only] if competitors == 1 => {
            if unread > 0 && only.segs.iter().any(is_param) {
                Placement::Blocked(only.id.clone())
            } else {
                Placement::Linked(only.id.clone())
            }
        }
        _ => Placement::Ambiguous(exact.iter().map(|r| r.id.clone()).collect()),
    }
}

fn method_fits(route: &str, request: &str) -> bool {
    ALL_METHODS.contains(&route) || route == request
}

fn is_param(seg: &Seg) -> bool {
    matches!(seg, Seg::Param(_))
}

/// Les segments d'une requête lus largement: sans barre finale, en minuscules.
fn broad_parts(parts: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = parts.iter().map(|p| p.to_ascii_lowercase()).collect();
    while out.len() > 1 && out.last().is_some_and(String::is_empty) {
        out.pop();
    }
    out
}

/// La route répond-elle à ces segments? En `broad`, la casse et la barre finale sont ignorées:
/// c'est la lecture qui sert à repérer les concurrentes, pas celle qui lie.
fn fit<S: AsRef<str>>(route: &Route, parts: &[S], broad: bool) -> Fit {
    let mut segs: &[Seg] = &route.segs;
    if broad {
        while segs.len() > 1 && segs.last() == Some(&Seg::Literal(String::new())) {
            segs = &segs[..segs.len() - 1];
        }
    }
    let wild = segs.contains(&Seg::Wild);
    // Un segment non évalué peut être facultatif: il peut manquer à la requête.
    let min = if wild {
        segs.len().saturating_sub(1)
    } else {
        segs.len()
    };
    if parts.len() < min || (!route.tail && parts.len() > segs.len()) {
        return Fit::No;
    }
    for (seg, part) in segs.iter().zip(parts) {
        let part = part.as_ref();
        match seg {
            Seg::Literal(l) if l == part || (broad && l.eq_ignore_ascii_case(part)) => {}
            Seg::Literal(_) => return Fit::No,
            Seg::Param(conv) if conv_fits(*conv, part) => {}
            Seg::Param(_) => return Fit::No,
            Seg::Wild => {}
        }
    }
    if wild || route.tail {
        Fit::Maybe
    } else {
        Fit::Yes
    }
}

fn conv_fits(conv: Conv, part: &str) -> bool {
    if part.is_empty() {
        return false;
    }
    match conv {
        Conv::Any => true,
        Conv::Int => part.bytes().all(|b| b.is_ascii_digit()),
        Conv::Float => part
            .split_once('.')
            .is_some_and(|(a, b)| digits(a) && digits(b)),
        Conv::Slug => part.split('-').all(|piece| {
            !piece.is_empty()
                && piece
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        }),
        Conv::Uuid => {
            let groups: Vec<&str> = part.split('-').collect();
            groups.len() == 5
                && groups
                    .iter()
                    .zip([8, 4, 4, 4, 12])
                    .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
        }
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// La route d'une obligation: `METHOD /chemin`.
fn route_of(o: &Obligation) -> Route {
    let (method, path) = o.name.split_once(' ').unwrap_or(("", o.name.as_str()));
    let method = method.to_ascii_uppercase();
    let mut unlinkable = None;
    let mut note = |why: String| {
        unlinkable.get_or_insert(why);
    };
    if o.detail.as_deref().is_some_and(|d| d.contains(RELATIVE)) {
        note("declared under a mount prefix that was not read".to_string());
    }
    if method.is_empty() || !path.starts_with('/') {
        note("the route has no absolute path the rule can read".to_string());
    }
    let ignored = method == "WEBSOCKET";
    let mut tail = method == "USE";
    if method == "USE" {
        note("middleware mounted on a prefix answers requests below it".to_string());
    }
    let mut segs = Vec::new();
    for part in path.strip_prefix('/').unwrap_or(path).split('/') {
        let (seg, wild, why) = segment(part);
        if let Some(why) = why {
            note(why);
        }
        tail |= wild;
        segs.push(seg);
    }
    Route {
        id: o.id.clone(),
        method,
        segs,
        tail,
        unlinkable,
        ignored,
    }
}

/// Un segment de chemin: ce qu'il est, s'il peut aussi couvrir ce qui suit, pourquoi il n'est pas
/// évaluable.
fn segment(part: &str) -> (Seg, bool, Option<String>) {
    let unknown = |why: String| (Seg::Wild, true, Some(why));
    let name = |s: &str| !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_');
    let conv = |c: &str| match c {
        "" | "str" | "string" => Some(Conv::Any),
        "int" | "integer" => Some(Conv::Int),
        "slug" => Some(Conv::Slug),
        "uuid" => Some(Conv::Uuid),
        "float" => Some(Conv::Float),
        _ => None,
    };
    if part.is_empty() {
        return (Seg::Literal(String::new()), false, None);
    }
    if let Some(n) = part.strip_prefix(':') {
        return if name(n) {
            (Seg::Param(Conv::Any), false, None)
        } else {
            unknown(format!(
                "`{part}` is a parameter form the rule does not read"
            ))
        };
    }
    for (open, close) in [('<', '>'), ('{', '}')] {
        if let Some(inner) = part.strip_prefix(open).and_then(|r| r.strip_suffix(close)) {
            let (c, n) = match (open, inner.split_once(':')) {
                ('<', Some((c, n))) => (c, n),
                ('{', Some((n, c))) => (c, n),
                _ => ("", inner),
            };
            return match (name(n), conv(c)) {
                (true, Some(conv)) => (Seg::Param(conv), false, None),
                _ => unknown(format!(
                    "`{part}` has a converter or a form the rule does not read"
                )),
            };
        }
    }
    if part.contains([
        ':', '<', '>', '{', '}', '*', '?', '(', ')', '[', ']', '+', '\\', '^', '$', '|',
    ]) {
        return unknown(format!("`{part}` is a segment form the rule does not read"));
    }
    (Seg::Literal(part.to_string()), false, None)
}

/// Le chemin d'un cas candidat: les paramètres deviennent `<nom>`.
fn route_candidate(o: &Obligation) -> String {
    let (method, path) = o.name.split_once(' ').unwrap_or(("GET", o.name.as_str()));
    let method = if ALL_METHODS.contains(&method) || method == "WEBSOCKET" {
        "GET"
    } else {
        method
    };
    let path = PARAM_BRACE.replace_all(path, "<$1>");
    let path = PARAM_ANGLE.replace_all(&path, "<$1>");
    let path = PARAM_COLON.replace_all(&path, "<$1>");
    serde_json::json!({ "method": method, "path": path }).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn route(name: &str, detail: Option<&str>) -> Route {
        route_of(&Obligation {
            id: format!("route:a.ts#{name}"),
            family: Family::Route,
            name: name.to_string(),
            site: "a.ts:1".to_string(),
            unit: None,
            detail: detail.map(str::to_string),
        })
    }

    fn fits(route: &Route, path: &str) -> Fit {
        let parts: Vec<&str> = path.strip_prefix('/').unwrap().split('/').collect();
        fit(route, &parts, false)
    }

    fn request(name: &str, method: &str, path: &str, status: u16) -> RecordedRequest {
        RecordedRequest {
            name: name.to_string(),
            method: method.to_string(),
            path: path.to_string(),
            full_path: path.to_string(),
            body: crate::http::RecordedBody::None,
            status,
        }
    }

    fn index(routes: &[(&str, Option<&str>)], unread: usize, reqs: &[RecordedRequest]) -> Index {
        let routes = routes.iter().map(|(n, d)| route(n, *d)).collect();
        Index::from_routes(routes, unread, reqs, None)
    }

    fn linked(index: &Index, name: &str) -> Vec<String> {
        let id = format!("route:a.ts#{name}");
        index
            .links
            .get(&id)
            .map(|c| c.iter().cloned().collect())
            .unwrap_or_default()
    }

    #[test]
    fn a_sole_exact_route_with_a_2xx_response_is_linked() {
        let i = index(
            &[("GET /a", None), ("GET /b", None)],
            0,
            &[request("r", "GET", "/a", 200)],
        );
        assert_eq!(linked(&i, "GET /a"), vec!["http:r"]);
        assert!(linked(&i, "GET /b").is_empty());
    }

    #[test]
    fn only_a_2xx_response_counts_and_the_others_are_cited() {
        for status in [100, 301, 302, 304, 400, 401, 404, 405, 500] {
            let i = index(&[("GET /a", None)], 0, &[request("r", "GET", "/a", status)]);
            assert!(linked(&i, "GET /a").is_empty(), "status {status}");
            assert!(i.discarded.contains_key("route:a.ts#GET /a"), "{status}");
        }
        for status in [200, 201, 204, 299] {
            let i = index(&[("GET /a", None)], 0, &[request("r", "GET", "/a", status)]);
            assert_eq!(linked(&i, "GET /a"), vec!["http:r"], "status {status}");
        }
    }

    #[test]
    fn a_competitor_that_reads_the_request_loosely_prevents_the_link() {
        // `/About` ne convient pas à `/about` au sens strict, mais une application qui ignore la
        // casse l'y enverrait: `/:slug` ne peut pas être liée à coup sûr.
        let i = index(
            &[("GET /about", None), ("GET /:slug", None)],
            0,
            &[request("r", "GET", "/About", 200)],
        );
        assert!(linked(&i, "GET /:slug").is_empty());
        assert!(linked(&i, "GET /about").is_empty());
        // La barre finale: `/about/` pour `/:slug/` strict ne convient pas, mais largement oui.
        let i = index(
            &[("GET /about", None), ("GET /about/", None)],
            0,
            &[request("r", "GET", "/about/", 200)],
        );
        assert!(linked(&i, "GET /about/").is_empty());
        assert!(linked(&i, "GET /about").is_empty());
    }

    #[test]
    fn a_route_that_cannot_be_linked_still_competes_with_an_exact_one() {
        let relative = Some("list; relative to a mount prefix that was not read");
        for competitor in [
            ("GET /users", relative),
            ("USE /users", None),
            ("GET /users/<path:p>", None),
            ("ALL /users", None),
        ] {
            let i = index(
                &[("GET /users", None), competitor],
                0,
                &[request("r", "GET", "/users", 200)],
            );
            assert!(
                linked(&i, "GET /users").is_empty(),
                "{competitor:?} must prevent the link"
            );
        }
    }

    #[test]
    fn a_websocket_route_never_competes_and_never_answers() {
        let i = index(
            &[("WEBSOCKET /ws", None)],
            0,
            &[request("r", "WEBSOCKET", "/ws", 200)],
        );
        assert!(linked(&i, "WEBSOCKET /ws").is_empty());
        let i = index(
            &[("GET /ws", None), ("WEBSOCKET /ws", None)],
            0,
            &[request("r", "GET", "/ws", 200)],
        );
        assert_eq!(linked(&i, "GET /ws"), vec!["http:r"]);
    }

    #[test]
    fn unread_route_sites_block_a_parameter_route_but_not_a_literal_one() {
        let reqs = [
            request("p", "GET", "/users/7", 200),
            request("l", "GET", "/health", 200),
        ];
        let i = index(&[("GET /users/:id", None), ("GET /health", None)], 2, &reqs);
        assert!(linked(&i, "GET /users/:id").is_empty());
        assert_eq!(linked(&i, "GET /health"), vec!["http:l"]);
        assert!(i.blocked.contains_key("route:a.ts#GET /users/:id"));
        let none = index(&[("GET /users/:id", None), ("GET /health", None)], 0, &reqs);
        assert_eq!(linked(&none, "GET /users/:id"), vec!["http:p"]);
    }

    #[test]
    fn parameters_of_every_syntax_take_one_segment() {
        for name in [
            "GET /users/:id",
            "GET /users/<id>",
            "GET /users/<int:id>",
            "GET /users/{id}",
            "GET /users/{id:int}",
        ] {
            let r = route(name, None);
            assert!(r.unlinkable.is_none(), "{name}");
            assert!(fits(&r, "/users/42") == Fit::Yes, "{name}");
            assert!(fits(&r, "/users/") == Fit::No, "{name}: empty segment");
            assert!(fits(&r, "/users/42/x") == Fit::No, "{name}: too deep");
            assert!(fits(&r, "/user/42") == Fit::No, "{name}: other literal");
        }
    }

    #[test]
    fn the_int_converter_refuses_a_segment_that_is_not_digits() {
        for name in ["GET /n/<int:id>", "GET /n/{id:int}"] {
            let r = route(name, None);
            assert!(fits(&r, "/n/12") == Fit::Yes);
            assert!(fits(&r, "/n/abc") == Fit::No);
            assert!(fits(&r, "/n/-1") == Fit::No);
            assert!(fits(&r, "/n/1.5") == Fit::No);
        }
        let any = route("GET /n/<id>", None);
        assert!(fits(&any, "/n/abc") == Fit::Yes);
    }

    #[test]
    fn slug_uuid_and_float_converters_have_their_own_shape() {
        assert!(conv_fits(Conv::Slug, "a-b-1"));
        assert!(!conv_fits(Conv::Slug, "A-b"));
        assert!(!conv_fits(Conv::Slug, "a--b"));
        assert!(conv_fits(
            Conv::Uuid,
            "123e4567-e89b-12d3-a456-426614174000"
        ));
        assert!(!conv_fits(Conv::Uuid, "123e4567"));
        assert!(conv_fits(Conv::Float, "1.5"));
        assert!(!conv_fits(Conv::Float, "15"));
    }

    #[test]
    fn a_form_the_rule_cannot_evaluate_is_never_linked() {
        for name in [
            "GET /files/<path:p>",
            "GET /files/*",
            "GET /a/:id?",
            "GET /a/:id(\\d+)",
            "GET /a/(.*)",
            "GET /a/{p:path}",
        ] {
            let r = route(name, None);
            assert!(r.unlinkable.is_some(), "{name} must not be linkable");
        }
        // Un joker final convient à ce qui prolonge le chemin, et seulement « peut-être ».
        let star = route("GET /files/*", None);
        assert!(fits(&star, "/files/a/b") == Fit::Maybe);
        assert!(fits(&star, "/other/a") == Fit::No);
    }

    #[test]
    fn a_relative_route_and_a_middleware_are_never_linked_but_still_compete() {
        let rel = route(
            "GET /users",
            Some("list; relative to a mount prefix that was not read"),
        );
        assert!(rel.unlinkable.is_some());
        assert!(fits(&rel, "/users") == Fit::Yes);
        let mw = route("USE /api", None);
        assert!(mw.unlinkable.is_some() && mw.tail);
        assert!(fits(&mw, "/api/x/y") == Fit::Maybe);
    }

    #[test]
    fn the_trailing_slash_and_the_case_are_strict() {
        let r = route("GET /users", None);
        assert!(fits(&r, "/users") == Fit::Yes);
        assert!(fits(&r, "/users/") == Fit::No);
        assert!(fits(&r, "/Users") == Fit::No);
        let root = route("GET /", None);
        assert!(fits(&root, "/") == Fit::Yes);
    }

    #[test]
    fn all_methods_fit_every_request_and_a_websocket_none() {
        assert!(method_fits("ALL", "DELETE"));
        assert!(method_fits("ANY", "GET"));
        assert!(method_fits("GET", "GET"));
        assert!(!method_fits("GET", "POST"));
        assert!(route("WEBSOCKET /ws", None).ignored);
        assert!(!route("GET /ws", None).ignored);
    }

    #[test]
    fn a_candidate_names_the_parameters() {
        let o = |name: &str| Obligation {
            id: format!("route:a#{name}"),
            family: Family::Route,
            name: name.to_string(),
            site: "a:1".to_string(),
            unit: None,
            detail: None,
        };
        assert_eq!(
            route_candidate(&o("GET /users/:id")),
            r#"{"method":"GET","path":"/users/<id>"}"#
        );
        assert_eq!(
            route_candidate(&o("ANY /api/<int:pk>/")),
            r#"{"method":"GET","path":"/api/<pk>/"}"#
        );
        assert_eq!(
            route_candidate(&o("POST /u/{id:int}")),
            r#"{"method":"POST","path":"/u/<id>"}"#
        );
    }
}
