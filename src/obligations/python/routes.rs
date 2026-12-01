//! Les routes: Flask, FastAPI, Starlette, Django, aiohttp, et les serveurs écrits à la main.

use std::collections::{HashMap, HashSet};

use tree_sitter::Node;

use super::ast::{
    Args, head, key, last, literal_string, literal_strings, method_call, parameter_names,
};
use super::{Ctx, Value, Var, clip, mounts};
use crate::lang::syntax::{self, line, named_children};
use crate::obligations::Family;

/// Les méthodes d'une application web qui enregistrent des routes sans être des décorateurs.
const REGISTRATIONS: &[&str] = &[
    "add_url_rule",
    "add_api_route",
    "add_api_websocket_route",
    "add_websocket_route",
    "add_route",
    "register_blueprint",
    "include_router",
    "mount",
];

/// Un nom qui porte une méthode de route: `route = app.route`.
#[derive(Clone, Debug)]
pub(super) struct RouteAlias {
    /// La bibliothèque de l'application, `None` quand le receveur vient d'ailleurs.
    library: Option<&'static str>,
    method: String,
    /// Le conteneur du receveur, pour ses préfixes de montage (vide: à la racine).
    place: Vec<String>,
}

/// Ce qu'est le second argument d'un `path()` de Django.
enum View<'t> {
    /// Une vue: une fonction, `X.as_view()`, une lambda, une vue décorée par Django.
    Plain,
    /// Une inclusion, avec l'expression qui porte les motifs inclus quand on la voit.
    Include(Option<Node<'t>>),
    /// Ni une vue reconnue ni une inclusion reconnue.
    Unknown,
}

/// Un nom qui désigne une liste de motifs plutôt qu'une vue: `urls`, `api_urls`,
/// `urlpatterns`, `admin.site.urls`.
fn looks_like_patterns(name: &str) -> bool {
    let name = name.to_lowercase();
    name.ends_with("urls") || name.ends_with("patterns")
}

const VERBS: &[&str] = &[
    "get", "post", "put", "patch", "delete", "head", "options", "trace",
];
/// Ce que `add_route("METHOD", "/path", handler)` d'aiohttp accepte en premier argument.
const METHOD_NAMES: &[&str] = &[
    "GET", "POST", "PUT", "PATCH", "DELETE", "HEAD", "OPTIONS", "TRACE", "*",
];
const NOT_LITERAL_PATH: &str = "route path is not a string literal";
const NOT_LITERAL_METHODS: &str = "route methods are not string literals";
const RAW_SERVER: &str = "requests are handled by a raw http server; routes cannot be enumerated";
const UNKNOWN_ORIGIN: &str =
    "a route may be declared on an object whose origin is not known in this file";
const COMPUTED_METHOD: &str =
    "route method is computed (getattr); the routes it declares are not enumerated";

/// Ce qu'un décorateur ou une méthode ajoute comme route.
#[derive(Clone, Copy)]
enum Kind<'a> {
    /// `@app.get(...)`: la méthode est le nom.
    Verb(&'a str),
    /// `@app.route(..., methods=[...])`, `@app.api_route(...)`: les méthodes sont un argument.
    Methods,
    Websocket,
    /// Une classe de vue: toutes les méthodes qu'elle définit.
    Any,
}

fn kind_of(method: &str) -> Option<Kind<'_>> {
    match method {
        "route" | "api_route" | "add_url_rule" | "add_api_route" => Some(Kind::Methods),
        "websocket" | "websocket_route" | "add_websocket_route" | "add_api_websocket_route" => {
            Some(Kind::Websocket)
        }
        "view" | "add_view" => Some(Kind::Any),
        verb => VERBS.contains(&verb).then_some(Kind::Verb(verb)),
    }
}

/// `route` sans indication de méthode: `GET` pour une fonction, `ANY` pour une classe.
fn default_methods(class: bool) -> Vec<String> {
    vec![if class { "ANY" } else { "GET" }.to_string()]
}

impl<'t> Ctx<'t> {
    /// Les décorateurs `@app.route(...)`, `@router.get(...)`, `@routes.get(...)` d'une fonction
    /// ou d'une classe.
    pub(super) fn route_decorated(&mut self, definition: Node<'t>, decorators: &[Node<'t>]) {
        let handler = definition
            .child_by_field_name("name")
            .map(|n| self.text(n).to_string());
        let class = definition.kind() == "class_definition";
        for decorator in decorators {
            let Some(call) = named_children(*decorator)
                .into_iter()
                .find(|n| n.kind() == "call")
            else {
                continue;
            };
            let detail = handler.as_ref().map(|h| format!("handler {h}"));
            let Some((receiver, method)) = method_call(call, self.source) else {
                // `route = app.route` puis `@route("/x")`.
                self.aliased_route(call, detail, class);
                continue;
            };
            let Some(kind) = kind_of(&method) else {
                continue;
            };
            // `@app.add_url_rule` n'est pas un décorateur de Flask: l'appel est lu par
            // `routes_call`, qui visite aussi l'appel du décorateur.
            if method.starts_with("add_") {
                continue;
            }
            self.route_or_site(call, receiver, kind, detail, class);
        }
    }

    /// `call` appelle un alias d'une méthode de route (`get = app.get`): ses routes.
    fn aliased_route(&mut self, call: Node<'t>, detail: Option<String>, class: bool) -> bool {
        let Some(alias) = call
            .child_by_field_name("function")
            .filter(|f| f.kind() == "identifier")
            .and_then(|f| self.tracked_key(f))
            .and_then(|k| self.route_aliases.get(&k).cloned())
        else {
            return false;
        };
        let Some(kind) = kind_of(&alias.method) else {
            return false;
        };
        let library = alias.library.unwrap_or_else(|| self.guess_library(kind));
        self.emit_routes_in(call, kind, library, detail, class, &alias.place);
        true
    }

    /// `name = app.route` (ou `name = autre_alias`): l'alias est suivi; toute autre affectation
    /// de `name` l'efface.
    pub(super) fn route_alias_assign(
        &mut self,
        left: Node<'t>,
        right: Node<'t>,
        plain: &str,
        target: &str,
    ) {
        let alias = if left.kind() == "identifier" {
            self.route_alias_of(right)
        } else {
            None
        };
        match alias {
            Some(alias) => {
                self.var_names.insert(plain.to_string());
                self.route_aliases.insert(target.to_string(), alias);
            }
            None => {
                self.route_aliases.remove(target);
            }
        }
    }

    fn route_alias_of(&self, node: Node<'t>) -> Option<RouteAlias> {
        match node.kind() {
            "attribute" => {
                let method = self
                    .text(node.child_by_field_name("attribute")?)
                    .to_string();
                kind_of(&method)?;
                if method.starts_with("add_") {
                    return None;
                }
                let receiver = node.child_by_field_name("object")?;
                let library = match self.route_origin(receiver) {
                    Origin::Framework(library) => Some(library),
                    Origin::Unknown if self.route_framework_imported() => None,
                    _ => return None,
                };
                let place = self.receiver_place(receiver);
                Some(RouteAlias {
                    library,
                    method,
                    place,
                })
            }
            "identifier" => self
                .tracked_key(node)
                .and_then(|k| self.route_aliases.get(&k).cloned()),
            _ => None,
        }
    }

    /// Une méthode de route d'une application web (`app.get`) ou un alias de méthode, pris comme
    /// valeur plutôt qu'appelé ou affecté à un nom: les routes qu'elle déclare ailleurs ne se
    /// voient pas.
    pub(super) fn route_method_reference(&mut self, node: Node<'t>) {
        let alias = node.kind() == "identifier"
            && self
                .tracked_key(node)
                .is_some_and(|k| self.route_aliases.contains_key(&k));
        if !alias {
            if node.kind() != "attribute" {
                return;
            }
            let Some(method) = node.child_by_field_name("attribute") else {
                return;
            };
            let method = self.text(method);
            if !(kind_of(method).is_some() || REGISTRATIONS.contains(&method)) {
                return;
            }
            let Some(receiver) = node.child_by_field_name("object") else {
                return;
            };
            if !matches!(self.route_origin(receiver), Origin::Framework(_)) {
                return;
            }
        }
        let Some(parent) = node.parent() else {
            return;
        };
        let is = |field: &str| {
            parent
                .child_by_field_name(field)
                .is_some_and(|n| n.id() == node.id())
        };
        // Un identifiant qui ne désigne pas la variable: `x.get`, `f(get=1)`, `def get()`.
        let not_the_variable = match parent.kind() {
            "attribute" => is("attribute"),
            "keyword_argument" | "function_definition" | "class_definition" => is("name"),
            _ => false,
        };
        if not_the_variable {
            return;
        }
        let consumed = match parent.kind() {
            "call" => is("function"),
            "assignment" => {
                is("left")
                    || parent
                        .child_by_field_name("left")
                        .is_some_and(|l| l.kind() == "identifier")
                        && self.route_alias_of(node).is_some()
            }
            "attribute" => is("object"),
            _ => false,
        };
        if !consumed {
            let reason = format!(
                "route method {} is used as a value; the routes it declares are not enumerated",
                clip(self.text(node))
            );
            self.unresolved(Family::Route, line(node), reason);
        }
    }

    /// Un constructeur ou une fonction de route d'un framework (`Route`, `path`, `web.get`) pris
    /// comme valeur: `partial(Route, methods=[...])`, `p = path`, une sous-classe. Ce qu'on en
    /// fait ensuite ne se lit pas.
    pub(super) fn route_constructor_reference(&mut self, node: Node<'t>, qualified: &str) {
        let constructor = match (head(qualified), last(qualified)) {
            ("django", "path" | "re_path" | "url" | "include") => qualified.contains(".urls"),
            (
                "starlette" | "fastapi",
                "Route" | "WebSocketRoute" | "APIRoute" | "APIWebSocketRoute" | "Mount" | "Host",
            ) => true,
            ("aiohttp", name) => {
                qualified.contains(".web") && (kind_of(name).is_some() || name == "static")
            }
            _ => false,
        };
        if !constructor {
            return;
        }
        let Some(parent) = node.parent() else {
            return;
        };
        let is = |field: &str| {
            parent
                .child_by_field_name(field)
                .is_some_and(|n| n.id() == node.id())
        };
        if (parent.kind() == "call" && is("function"))
            || (parent.kind() == "attribute" && is("object"))
        {
            return;
        }
        // Une annotation de type, ou `isinstance(x, Route)`, ne déclare rien.
        let mut current = node;
        for _ in 0..6 {
            let Some(p) = current.parent() else {
                break;
            };
            if matches!(p.kind(), "type" | "generic_type") {
                return;
            }
            if p.kind() == "call"
                && p.child_by_field_name("function")
                    .is_some_and(|f| matches!(self.text(f), "isinstance" | "issubclass"))
            {
                return;
            }
            current = p;
        }
        let reason = format!(
            "route constructor {} is used as a value; the routes it builds are not enumerated",
            clip(self.text(node))
        );
        self.unresolved(Family::Route, line(node), reason);
    }

    /// Les routes d'un `receveur.route(...)` appliqué à un gestionnaire; un receveur d'origine
    /// inconnue dont rien ne dit qu'il est une application web donne un site, pas un silence.
    fn route_or_site(
        &mut self,
        call: Node<'t>,
        receiver: Node<'t>,
        kind: Kind,
        detail: Option<String>,
        class: bool,
    ) {
        if let Some(library) = self.route_library(call, receiver, kind) {
            self.emit_routes(call, kind, library, detail, class);
        } else if matches!(self.route_origin(receiver), Origin::Unknown) {
            self.unresolved(Family::Route, line(call), UNKNOWN_ORIGIN);
        }
    }

    /// `app.get("/g")(secret)`, `app.route("/x", methods=[...])(view)`: le décorateur appelé à la
    /// main. `getattr(app, method)("/x")(view)`: une méthode calculée, un site.
    fn route_call_form(&mut self, call: Node<'t>, function: Node<'t>) {
        if function.kind() != "call" {
            return;
        }
        if method_call(function, self.source).is_none() {
            let detail = Args::read(call, self.source)
                .positional
                .first()
                .map(|h| format!("handler {}", clip(self.text(*h))));
            if self.aliased_route(function, detail, false) {
                return;
            }
        }
        if let Some((receiver, method)) = method_call(function, self.source)
            && let Some(kind) = kind_of(&method)
            && !method.starts_with("add_")
        {
            let detail = Args::read(call, self.source)
                .positional
                .first()
                .map(|h| format!("handler {}", clip(self.text(*h))));
            self.route_or_site(function, receiver, kind, detail, false);
            return;
        }
        let Some(inner) = function.child_by_field_name("function") else {
            return;
        };
        if inner.kind() != "identifier"
            || self.text(inner) != "getattr"
            || self.qualify(inner).is_some()
        {
            return;
        }
        let args = Args::read(function, self.source);
        let Some(receiver) = args.positional.first().copied() else {
            return;
        };
        let origin = self.route_origin(receiver);
        let rooted = Args::read(call, self.source)
            .get(0, "path")
            .and_then(|n| literal_string(n, self.source))
            .is_some_and(|p| p.starts_with('/'));
        let web = matches!(origin, Origin::Framework(_))
            || (matches!(origin, Origin::Unknown) && (rooted || self.route_framework_imported()));
        if web {
            self.unresolved(Family::Route, line(call), COMPUTED_METHOD);
        }
    }

    /// La bibliothèque d'un receveur de route; `None` quand ce n'est pas une application web.
    fn route_library(
        &self,
        call: Node<'t>,
        receiver: Node<'t>,
        kind: Kind,
    ) -> Option<&'static str> {
        match self.route_origin(receiver) {
            Origin::Framework(library) => Some(library),
            Origin::Other => None,
            Origin::Unknown => {
                let args = Args::read(call, self.source);
                let rooted = args
                    .get(0, "path")
                    .and_then(|n| literal_string(n, self.source))
                    .is_some_and(|p| p.starts_with('/'));
                (rooted || self.route_framework_imported()).then(|| self.guess_library(kind))
            }
        }
    }

    /// La bibliothèque qu'un receveur inconnu a le plus de chances d'être.
    fn guess_library(&self, kind: Kind) -> &'static str {
        ["fastapi", "flask", "quart", "starlette", "aiohttp"]
            .into_iter()
            .find(|m| self.imports.has(m))
            .map_or(
                if matches!(kind, Kind::Methods) {
                    "flask"
                } else {
                    "fastapi"
                },
                |m| if m == "quart" { "flask" } else { m },
            )
    }

    /// Les routes d'un appel de décorateur ou de `add_*`: une par méthode et par préfixe de
    /// montage du receveur.
    fn emit_routes(
        &mut self,
        call: Node<'t>,
        kind: Kind,
        library: &str,
        detail: Option<String>,
        class: bool,
    ) {
        let place = self.route_place(call);
        self.emit_routes_in(call, kind, library, detail, class, &place);
    }

    /// Les routes d'un appel déclarées dans les conteneurs `place` (vide: à la racine).
    fn emit_routes_in(
        &mut self,
        call: Node<'t>,
        kind: Kind,
        library: &str,
        detail: Option<String>,
        class: bool,
        place: &[String],
    ) {
        let args = Args::read(call, self.source);
        let at = line(call);
        self.recognise(Family::Route, library);
        let (path, methods) = self.path_and_methods(&args, kind, class);
        let Some(methods) = methods else {
            self.unresolved(Family::Route, at, NOT_LITERAL_METHODS);
            return;
        };
        let Some(path) = path.and_then(|n| literal_string(n, self.source)) else {
            self.unresolved(Family::Route, at, NOT_LITERAL_PATH);
            return;
        };
        let paths = self.mounted_paths(place, &path);
        for method in methods {
            for (path, relative) in &paths {
                let detail = if *relative {
                    Some(mounts::relative_detail(detail.clone()))
                } else {
                    detail.clone()
                };
                self.found(Family::Route, format!("{method} {path}"), at, None, detail);
            }
        }
    }

    /// Le chemin et les méthodes; les méthodes sont `None` quand `methods=` n'est pas un littéral.
    fn path_and_methods(
        &self,
        args: &Args<'t>,
        kind: Kind,
        class: bool,
    ) -> (Option<Node<'t>>, Option<Vec<String>>) {
        let path = args.get(0, "path").or_else(|| args.keyword("rule"));
        match kind {
            Kind::Verb(verb) => (path, Some(vec![verb.to_uppercase()])),
            Kind::Websocket => (path, Some(vec!["WEBSOCKET".to_string()])),
            Kind::Any => (path, Some(vec!["ANY".to_string()])),
            Kind::Methods => self.route_methods(args, path, class),
        }
    }

    /// `route("/p", methods=[...])`, ou la forme d'aiohttp `route("GET", "/p")`.
    fn route_methods(
        &self,
        args: &Args<'t>,
        path: Option<Node<'t>>,
        class: bool,
    ) -> (Option<Node<'t>>, Option<Vec<String>>) {
        if let [method, path, ..] = args.positional[..]
            && let Some(method) = literal_string(method, self.source)
            && METHOD_NAMES.contains(&method.to_uppercase().as_str())
        {
            let method = if method == "*" {
                "ANY".to_string()
            } else {
                method.to_uppercase()
            };
            return (Some(path), Some(vec![method]));
        }
        let methods = match args.keyword("methods") {
            None => Some(default_methods(class)),
            Some(node) => literal_strings(node, self.source)
                .map(|ms| ms.iter().map(|m| m.to_uppercase()).collect()),
        };
        (path, methods)
    }

    pub(super) fn routes_call(&mut self, call: Node<'t>) {
        let Some(function) = call.child_by_field_name("function") else {
            return;
        };
        if let Some(qualified) = self.qualify(function) {
            self.qualified_route_call(call, &qualified);
        }
        self.route_call_form(call, function);
        if let Some((receiver, method)) = method_call(call, self.source) {
            self.urlpatterns_call(call, receiver, &method);
            self.server_method_call(call, &method);
            self.route_method_call(call, receiver, &method);
        }
    }

    /// Les appels de fonctions que les imports désignent: `path(...)`, `Route(...)`, `web.get(...)`
    /// et les constructeurs de serveurs.
    fn qualified_route_call(&mut self, call: Node<'t>, qualified: &str) {
        let at = line(call);
        match (head(qualified), last(qualified)) {
            ("django", "path") => self.django_path(call),
            ("django", "re_path" | "url") => self.django_regex(call),
            ("django", "include") => self.unresolved(Family::Route, at, prefix_note("include()")),
            ("starlette" | "fastapi", "Route" | "APIRoute") => self.starlette_route(call, false),
            ("starlette" | "fastapi", "WebSocketRoute" | "APIWebSocketRoute") => {
                self.starlette_route(call, true);
            }
            // `Mount` est lu par `read_mounts`; `Host` sert ses routes sous un nom d'hôte.
            ("starlette" | "fastapi", "Mount") => {}
            ("starlette" | "fastapi", "Host") => {
                self.unresolved(Family::Route, at, prefix_note("Host"));
            }
            ("aiohttp", "static") => self.unresolved(Family::Route, at, prefix_note("web.static")),
            ("aiohttp", name) => {
                if let Some(kind) = kind_of(name) {
                    let detail = self.handler_detail(call, 1);
                    self.emit_routes(call, kind, "aiohttp", detail, false);
                }
            }
            _ if stdlib_server(qualified) => self.stdlib_server_site(call, qualified),
            (_, constructor) => self.prefix_constructor(call, qualified, constructor),
        }
    }

    /// Un serveur de la bibliothèque standard démarré par programme: ce qu'il sert ne s'énumère
    /// pas (méthodes XML-RPC, protocole d'un serveur de sockets, application WSGI).
    fn stdlib_server_site(&mut self, call: Node<'t>, qualified: &str) {
        let at = line(call);
        let http = matches!(head(qualified), "http" | "socketserver" | "SocketServer")
            || qualified == "wsgiref.simple_server.make_server"
            || last(qualified) == "make_server";
        if http {
            self.unresolved(Family::Route, at, RAW_SERVER);
        } else {
            let reason =
                format!("a server is started with {qualified}; what it serves is not enumerated");
            self.unresolved(Family::Route, at, reason);
        }
    }

    /// `loop.create_server(...)`, `sock.listen()` dans un fichier qui importe `socket`: un service
    /// ouvert sans framework.
    fn server_method_call(&mut self, call: Node<'t>, method: &str) {
        let socket = ["socket", "_socket", "ssl"]
            .iter()
            .any(|m| self.imports.has(m));
        let serves = match method {
            "create_server" | "create_unix_server" => true,
            "create_datagram_endpoint" => Args::read(call, self.source)
                .keyword("local_addr")
                .is_some(),
            "listen" | "accept" => socket,
            _ => false,
        };
        if serves {
            let reason =
                format!("a server is opened with {method}(); what it serves is not enumerated");
            self.unresolved(Family::Route, line(call), reason);
        }
    }

    /// `FastAPI(root_path=...)`, `Api(prefix=...)` et `Namespace(...)` de Flask-RESTful/RESTX.
    /// `Blueprint(url_prefix=...)` et `APIRouter(prefix=...)` sont composés par `read_mounts`.
    fn prefix_constructor(&mut self, call: Node<'t>, qualified: &str, constructor: &str) {
        let keyword = match (head(qualified), constructor) {
            ("fastapi", "FastAPI") => "root_path",
            ("flask_restful" | "flask_restx" | "flask_restplus", "Api") => "prefix",
            // Un espace de noms est monté sous `/<nom>` sauf `path=`: toujours un préfixe.
            ("flask_restx" | "flask_restplus", "Namespace") => {
                self.unresolved(Family::Route, line(call), prefix_note("Namespace"));
                return;
            }
            _ => return,
        };
        let args = Args::read(call, self.source);
        if self.has_prefix(&args, keyword) {
            self.unresolved(Family::Route, line(call), prefix_note(keyword));
        }
    }

    /// Le mot-clé est donné et n'est pas la chaîne vide.
    fn has_prefix(&self, args: &Args<'t>, keyword: &str) -> bool {
        args.keyword(keyword)
            .is_some_and(|n| literal_string(n, self.source).is_none_or(|p| !p.is_empty()))
    }

    /// `path("route/", view)`: la route. Une vue qui est une inclusion (`include(...)`, un tuple
    /// ou une liste de motifs, `admin.site.urls`, un appel qu'on ne sait pas être une vue) monte
    /// d'autres motifs sous ce préfixe: un site, et les motifs inclus du fichier sont nommés sous le
    /// préfixe, jamais à la racine.
    fn django_path(&mut self, call: Node<'t>) {
        let args = Args::read(call, self.source);
        let at = line(call);
        self.recognise(Family::Route, "django");
        let view = args.get(1, "view");
        match view.map(|v| self.django_view(v, 0)) {
            Some(View::Plain) | None => {}
            // `include(...)` signale déjà son préfixe.
            Some(View::Include(_)) if view.is_some_and(|v| self.is_include(v)) => return,
            // Une liste du fichier faite de `path()`: ses routes portent le préfixe.
            Some(View::Include(Some(content))) if self.followed_patterns(content) => return,
            Some(View::Include(_) | View::Unknown) => {
                let what = view.map_or_else(String::new, |v| clip(self.text(v)));
                self.unresolved(
                    Family::Route,
                    at,
                    prefix_note(&format!("path() view {what}")),
                );
                return;
            }
        }
        let Some(literal) = args
            .get(0, "route")
            .and_then(|n| literal_string(n, self.source))
        else {
            self.unresolved(Family::Route, at, NOT_LITERAL_PATH);
            return;
        };
        for prefix in self.django_prefixes(call, 0) {
            let full = format!("{prefix}{literal}");
            let name = if full.starts_with('/') {
                full.clone()
            } else {
                format!("/{full}")
            };
            let under = if prefix.is_empty() {
                String::new()
            } else {
                format!(" under \"{prefix}\"")
            };
            let detail = format!(
                "path literal \"{literal}\"{under}{}",
                view.map(|v| format!("; view {}", clip(self.text(v))))
                    .unwrap_or_default()
            );
            self.found(Family::Route, format!("ANY {name}"), at, None, Some(detail));
        }
    }

    /// `re_path(...)`, `url(...)`: une expression régulière, un site; avec une vue qui est une
    /// inclusion, un préfixe en plus.
    fn django_regex(&mut self, call: Node<'t>) {
        let at = line(call);
        self.unresolved(Family::Route, at, "route is a regular expression");
        let view = Args::read(call, self.source).get(1, "view");
        if let Some(view) = view
            && !self.is_include(view)
            && !matches!(self.django_view(view, 0), View::Plain)
        {
            let what = clip(self.text(view));
            self.unresolved(
                Family::Route,
                at,
                prefix_note(&format!("re_path() view {what}")),
            );
        }
    }

    /// Les motifs montés sont une liste du fichier dont chaque élément est un `path()`,
    /// `re_path()` ou `url()` de Django: chacun reçoit le préfixe ou laisse son propre site.
    fn followed_patterns(&self, content: Node<'t>) -> bool {
        let list = match content.kind() {
            "list" => Some(content),
            "identifier" => self.pattern_list(self.text(content)),
            _ => None,
        };
        list.is_some_and(|l| {
            named_children(l)
                .into_iter()
                .filter(|n| n.kind() != "comment")
                .all(|n| self.is_django_pattern(n))
        })
    }

    fn is_include(&self, node: Node<'t>) -> bool {
        node.kind() == "call"
            && node
                .child_by_field_name("function")
                .and_then(|f| self.qualify(f))
                .is_some_and(|q| head(&q) == "django" && last(&q) == "include")
    }

    /// `path()`, `re_path()` ou `url()` de Django.
    fn is_django_pattern(&self, call: Node<'t>) -> bool {
        call.kind() == "call"
            && call
                .child_by_field_name("function")
                .and_then(|f| self.qualify(f))
                .is_some_and(|q| {
                    head(&q) == "django" && matches!(last(&q), "path" | "re_path" | "url")
                })
    }

    /// Ce qu'est le second argument d'un `path()`: une vue, une inclusion (avec les motifs
    /// qu'elle monte quand ils sont dans le fichier), ou on ne sait pas.
    fn django_view(&self, view: Node<'t>, depth: usize) -> View<'t> {
        if depth > 4 {
            return View::Unknown;
        }
        match view.kind() {
            "lambda" => View::Plain,
            "parenthesized_expression" => named_children(view)
                .first()
                .map_or(View::Unknown, |inner| self.django_view(*inner, depth + 1)),
            // `(patterns, app_name, namespace)`, la forme que rend `include()`.
            // Une liste est elle-même les motifs montés.
            "list" => View::Include(Some(view)),
            "tuple" => View::Include(
                named_children(view)
                    .into_iter()
                    .find(|n| n.kind() != "comment"),
            ),
            "attribute" => {
                let name = last(self.text(view));
                if looks_like_patterns(name) {
                    View::Include(None)
                } else {
                    View::Plain
                }
            }
            "identifier" => {
                let name = self.text(view);
                // Une liste affectée au niveau du module: suivie par son nom, avec ce qu'on lui
                // ajoute ensuite.
                if self.pattern_list(name).is_some() {
                    return View::Include(Some(view));
                }
                if let Some(right) = self.module_assignment(name)
                    && !matches!(self.django_view(right, depth + 1), View::Plain)
                {
                    return self.django_view(right, depth + 1);
                }
                if looks_like_patterns(name) {
                    View::Include(Some(view))
                } else {
                    View::Plain
                }
            }
            "call" => {
                if self.is_include(view) {
                    let args = Args::read(view, self.source);
                    let content = args.get(0, "arg").map(|a| {
                        if a.kind() == "tuple" {
                            named_children(a)
                                .into_iter()
                                .find(|n| n.kind() != "comment")
                                .unwrap_or(a)
                        } else {
                            a
                        }
                    });
                    return View::Include(content);
                }
                if method_call(view, self.source).is_some_and(|(_, m)| m == "as_view") {
                    return View::Plain;
                }
                // `login_required(v)`, `cache_page(60)(v)`: un décorateur de vue de Django.
                let mut function = view.child_by_field_name("function");
                for _ in 0..2 {
                    let Some(f) = function else {
                        break;
                    };
                    if self
                        .qualify(f)
                        .is_some_and(|q| head(&q) == "django" && q.contains(".decorators."))
                    {
                        return View::Plain;
                    }
                    function = (f.kind() == "call")
                        .then(|| f.child_by_field_name("function"))
                        .flatten();
                }
                View::Unknown
            }
            _ => View::Unknown,
        }
    }

    /// La première liste affectée à `name` au niveau du module (`api = [path(...)]`); ce
    /// qu'on lui fait ensuite est lu par `urlpatterns` et `django_list_reference`.
    fn pattern_list(&self, name: &str) -> Option<Node<'t>> {
        named_children(self.root)
            .into_iter()
            .filter(|s| s.kind() == "expression_statement")
            .filter_map(|s| {
                named_children(s)
                    .into_iter()
                    .find(|n| n.kind() == "assignment")
            })
            .filter(|a| {
                a.child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && self.text(l) == name)
            })
            .filter_map(|a| a.child_by_field_name("right"))
            .find(|r| r.kind() == "list")
    }

    /// La valeur de la dernière affectation `name = valeur` au niveau du module.
    pub(super) fn module_assignment(&self, name: &str) -> Option<Node<'t>> {
        named_children(self.root)
            .into_iter()
            .filter(|s| s.kind() == "expression_statement")
            .filter_map(|s| {
                named_children(s)
                    .into_iter()
                    .find(|n| n.kind() == "assignment")
            })
            .filter(|a| {
                a.child_by_field_name("left")
                    .is_some_and(|l| l.kind() == "identifier" && self.text(l) == name)
            })
            .filter_map(|a| a.child_by_field_name("right"))
            .last()
    }

    /// Les motifs que chaque inclusion du fichier monte: pour chaque `path()` inclus, les appels
    /// `path()`/`re_path()` qui l'incluent. Lu une fois, avant le parcours.
    pub(super) fn read_django_mounts(&mut self) {
        if !self.imports.has("django") {
            return;
        }
        let mut patterns = Vec::new();
        let mut assignments: Vec<(String, Node<'t>)> = Vec::new();
        let mut appended: Vec<(String, Node<'t>)> = Vec::new();
        syntax::walk(self.root, |node| match node.kind() {
            "call" => {
                if self.is_django_pattern(node) {
                    patterns.push(node);
                }
                if let Some((receiver, method)) = method_call(node, self.source)
                    && matches!(method.as_str(), "append" | "extend" | "insert")
                    && receiver.kind() == "identifier"
                    && let Some(args) = node.child_by_field_name("arguments")
                {
                    appended.push((self.text(receiver).to_string(), args));
                }
            }
            "assignment" | "augmented_assignment" => {
                if let (Some(left), Some(right)) = (
                    node.child_by_field_name("left"),
                    node.child_by_field_name("right"),
                ) && left.kind() == "identifier"
                {
                    assignments.push((self.text(left).to_string(), right));
                }
            }
            _ => {}
        });
        let ids: HashSet<usize> = patterns.iter().map(Node::id).collect();
        let mut mounts: HashMap<usize, Vec<Node<'t>>> = HashMap::new();
        let mut lists = HashSet::new();
        for mount in &patterns {
            let Some(view) = Args::read(*mount, self.source).get(1, "view") else {
                continue;
            };
            let View::Include(Some(content)) = self.django_view(view, 0) else {
                continue;
            };
            let mut roots = Vec::new();
            match content.kind() {
                "identifier" => {
                    let name = self.text(content);
                    lists.insert(name.to_string());
                    roots.extend(
                        assignments
                            .iter()
                            .chain(&appended)
                            .filter(|(n, _)| n == name)
                            .map(|(_, r)| *r),
                    );
                }
                _ => roots.push(content),
            }
            for root in roots {
                let mut seen = 0;
                syntax::walk(root, |node| {
                    seen += 1;
                    if seen < 20_000 && node.id() != mount.id() && ids.contains(&node.id()) {
                        mounts.entry(node.id()).or_default().push(*mount);
                    }
                });
            }
        }
        self.django_mounts = mounts;
        self.django_lists = lists;
    }

    /// Les préfixes sous lesquels un `path()` est monté dans le fichier: `[""]` à la racine,
    /// rien quand toutes ses inclusions sont sous une expression régulière ou un préfixe calculé
    /// (le site est à l'inclusion).
    fn django_prefixes(&self, call: Node<'t>, depth: usize) -> Vec<String> {
        let Some(mounts) = self.django_mounts.get(&call.id()) else {
            return vec![String::new()];
        };
        if depth >= 8 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for mount in mounts {
            let is_path = mount
                .child_by_field_name("function")
                .and_then(|f| self.qualify(f))
                .is_some_and(|q| last(&q) == "path");
            let literal = Args::read(*mount, self.source)
                .get(0, "route")
                .and_then(|n| literal_string(n, self.source));
            let (true, Some(literal)) = (is_path, literal) else {
                continue;
            };
            for prefix in self.django_prefixes(*mount, depth + 1) {
                if out.len() < 64 {
                    out.push(format!("{prefix}{literal}"));
                }
            }
        }
        out.sort();
        out.dedup();
        out
    }

    /// `Route("/path", endpoint, methods=[...])` de Starlette.
    fn starlette_route(&mut self, call: Node<'t>, websocket: bool) {
        let kind = if websocket {
            Kind::Websocket
        } else {
            Kind::Methods
        };
        let args = Args::read(call, self.source);
        let detail = args
            .get(1, "endpoint")
            .map(|n| format!("handler {}", clip(self.text(n))));
        self.emit_routes(call, kind, "starlette", detail, false);
    }

    /// Les méthodes d'enregistrement: `add_url_rule`, `add_api_route`, `add_get`, `mount`...
    fn route_method_call(&mut self, call: Node<'t>, receiver: Node<'t>, method: &str) {
        let origin = self.route_origin(receiver);
        if matches!(origin, Origin::Other) {
            return;
        }
        let known = matches!(origin, Origin::Framework(_));
        let router =
            key(receiver, self.source).is_some_and(|k| k.to_lowercase().contains("router"));
        let aiohttp = self.imports.has("aiohttp") || router;
        let web = known || self.route_framework_imported();
        let at = line(call);
        match method {
            "add_url_rule" => self.emit_flask_rule(call),
            "add_api_route" | "add_api_websocket_route" | "add_websocket_route" if web => {
                let library = if method == "add_websocket_route" {
                    "starlette"
                } else {
                    "fastapi"
                };
                self.emit_registered(call, method, library, 1);
            }
            "add_route" => self.add_route(call, web),
            "add_view" if aiohttp || known => self.emit_registered(call, method, "aiohttp", 1),
            "add_get" | "add_post" | "add_put" | "add_patch" | "add_delete" | "add_head"
            | "add_options"
                if aiohttp || known =>
            {
                let verb = method.trim_start_matches("add_");
                self.emit_routes(
                    call,
                    Kind::Verb(verb),
                    "aiohttp",
                    self.handler_detail(call, 1),
                    false,
                );
            }
            "add_resource" => self.add_resource(call, aiohttp || known),
            "add_static" if aiohttp || known => {
                self.unresolved(Family::Route, at, prefix_note("add_static"));
            }
            // Les montages sont composés par `read_mounts`.
            "register_blueprint" | "include_router" if web => {}
            // Flask-RESTX: `api.namespace("users")` et `api.add_namespace(ns, path=...)` montent
            // les ressources sous un préfixe.
            "namespace" | "add_namespace"
                if ["flask_restx", "flask_restplus"]
                    .iter()
                    .any(|m| self.imports.has(m)) =>
            {
                self.unresolved(Family::Route, at, prefix_note(method));
            }
            // Le `mount` d'un conteneur suivi est composé par `read_mounts`.
            "mount" if known && self.receiver_place(receiver).is_empty() => {
                self.unresolved(Family::Route, at, prefix_note("mount"));
            }
            "register"
                if (router || self.is_drf_router(receiver))
                    && self.imports.has("rest_framework") =>
            {
                self.unresolved(Family::Route, at, "routes are generated by a DRF router");
            }
            // Une méthode d'enregistrement sur un objet d'origine inconnue, dans un fichier qui
            // n'importe aucun framework: peut-être une route, un site.
            m if matches!(origin, Origin::Unknown)
                && ((m.starts_with("add_") && kind_of(m).is_some())
                    || matches!(m, "add_static" | "register_blueprint" | "include_router")) =>
            {
                self.unresolved(Family::Route, at, UNKNOWN_ORIGIN);
            }
            // Toute autre méthode n'enregistre pas de route (`get`, `route` appelés sans
            // gestionnaire sont lus par `route_call_form` sur l'appel englobant).
            _ => {}
        }
    }

    /// Le gestionnaire passé en argument `index`, en détail.
    fn handler_detail(&self, call: Node<'t>, index: usize) -> Option<String> {
        let args = Args::read(call, self.source);
        args.get(index, "handler")
            .or_else(|| args.keyword("endpoint"))
            .map(|n| format!("handler {}", clip(self.text(n))))
    }

    fn emit_registered(&mut self, call: Node<'t>, method: &str, library: &str, handler: usize) {
        let kind = kind_of(method).unwrap_or(Kind::Methods);
        let detail = self.handler_detail(call, handler);
        self.emit_routes(call, kind, library, detail, false);
    }

    /// `app.add_url_rule("/p", "endpoint", view, methods=[...])` de Flask.
    fn emit_flask_rule(&mut self, call: Node<'t>) {
        let args = Args::read(call, self.source);
        let view = args.get(2, "view_func");
        let class_view =
            view.is_some_and(|v| method_call(v, self.source).is_some_and(|(_, m)| m == "as_view"));
        let detail = view.map(|v| format!("handler {}", clip(self.text(v))));
        self.emit_routes(
            call,
            Kind::Methods,
            "flask",
            detail,
            class_view && args.keyword("methods").is_none(),
        );
    }

    /// `add_route("GET", "/p", handler)` d'aiohttp ou `add_route("/p", endpoint)` de Starlette.
    fn add_route(&mut self, call: Node<'t>, web: bool) {
        let args = Args::read(call, self.source);
        let aiohttp = args
            .positional
            .first()
            .and_then(|n| literal_string(*n, self.source))
            .is_some_and(|m| METHOD_NAMES.contains(&m.to_uppercase().as_str()));
        if aiohttp {
            self.emit_routes(
                call,
                Kind::Methods,
                "aiohttp",
                self.handler_detail(call, 2),
                false,
            );
        } else if web {
            self.emit_routes(
                call,
                Kind::Methods,
                "starlette",
                self.handler_detail(call, 1),
                false,
            );
        } else {
            // `route_method_call` n'arrive ici que pour une origine inconnue.
            self.unresolved(Family::Route, line(call), UNKNOWN_ORIGIN);
        }
    }

    /// `add_resource("/p")` d'aiohttp, ou `api.add_resource(Resource, "/a", "/b")` de Flask-RESTful.
    fn add_resource(&mut self, call: Node<'t>, aiohttp: bool) {
        let args = Args::read(call, self.source);
        let at = line(call);
        let first_is_path = args
            .positional
            .first()
            .is_some_and(|n| n.kind() == "string");
        if first_is_path && aiohttp {
            self.unresolved(
                Family::Route,
                at,
                "route is added through a resource object",
            );
        } else if !first_is_path
            && ["flask_restful", "flask_restx", "flask_restplus"]
                .iter()
                .any(|m| self.imports.has(m))
        {
            self.restful_resource(call, &args);
        } else {
            self.unresolved(Family::Route, at, UNKNOWN_ORIGIN);
        }
    }

    fn restful_resource(&mut self, call: Node<'t>, args: &Args<'t>) {
        let at = line(call);
        self.recognise(Family::Route, "flask");
        let detail = args
            .positional
            .first()
            .map(|n| format!("handler {}", clip(self.text(*n))));
        for node in args.positional.iter().skip(1) {
            match literal_string(*node, self.source) {
                Some(path) => self.found(
                    Family::Route,
                    format!("ANY {path}"),
                    at,
                    None,
                    detail.clone(),
                ),
                None => self.unresolved(Family::Route, at, NOT_LITERAL_PATH),
            }
        }
    }

    /// La classe répond aux requêtes à la main: `BaseHTTPRequestHandler`, `socketserver`.
    pub(super) fn is_raw_handler(&self, class: Node<'t>) -> bool {
        let Some(bases) = class.child_by_field_name("superclasses") else {
            return false;
        };
        named_children(bases).into_iter().any(|base| {
            self.qualify(base).is_some_and(|q| match head(&q) {
                "http" => last(&q).ends_with("HTTPRequestHandler"),
                "socketserver" | "SocketServer" => last(&q).ends_with("RequestHandler"),
                // Un gestionnaire ou un serveur XML-RPC ou WSGI étendu: ses méthodes servent.
                "xmlrpc" | "wsgiref" => {
                    let name = last(&q);
                    name.ends_with("Handler") || name.ends_with("Server")
                }
                _ => false,
            })
        })
    }

    /// Une classe qui répond aux requêtes à la main.
    pub(super) fn raw_server_class(&mut self, class: Node<'t>) {
        if self.is_raw_handler(class) {
            self.unresolved(Family::Route, line(class), RAW_SERVER);
        }
    }

    /// Une fonction WSGI (`environ, start_response`) ou ASGI (`scope, receive, send`) dans un
    /// fichier sans framework dont on sache lire les routes.
    pub(super) fn raw_callable(&mut self, function: Node<'t>) {
        if self.route_framework_imported() {
            return;
        }
        let names = parameter_names(function, self.source);
        let has = |n: &str| names.iter().any(|p| p == n);
        if has("start_response") || (has("scope") && has("receive") && has("send")) {
            self.unresolved(
                Family::Route,
                line(function),
                "requests are handled by a raw WSGI or ASGI callable; routes cannot be enumerated",
            );
        }
    }
}

/// Un constructeur ou une fonction de la bibliothèque standard (Python 3.13) qui ouvre un service:
/// serveurs de `http.server`, `socketserver`, `xmlrpc.server` (et ses gestionnaires CGI),
/// `wsgiref`, `asyncio.start_server`, `socket.create_server`, `multiprocessing.connection.Listener`
/// et les gestionnaires de `multiprocessing.managers`.
fn stdlib_server(qualified: &str) -> bool {
    let name = last(qualified);
    match head(qualified) {
        "http" => {
            qualified.starts_with("http.server.") && (name.ends_with("Server") || name == "test")
        }
        "socketserver" | "SocketServer" => name.ends_with("Server"),
        "xmlrpc" => {
            qualified.starts_with("xmlrpc.server.")
                && (name.ends_with("Server") || name.ends_with("CGIXMLRPCRequestHandler"))
        }
        "wsgiref" => {
            name == "make_server"
                || name.ends_with("Server")
                || (qualified.starts_with("wsgiref.handlers.") && name.ends_with("Handler"))
        }
        "asyncio" => matches!(name, "start_server" | "start_unix_server"),
        "socket" => name == "create_server",
        "multiprocessing" => {
            name == "Listener" || (qualified.contains(".managers.") && name.ends_with("Manager"))
        }
        _ => false,
    }
}

fn prefix_note(what: &str) -> String {
    format!("routes are mounted under a prefix ({what}); listed paths under it are relative")
}

/// D'où vient le receveur d'une déclaration de route.
enum Origin {
    /// Un objet que le fichier a construit avec un framework web.
    Framework(&'static str),
    /// Une origine prouvée étrangère: littéral, conteneur, client HTTP, module qui n'est pas un
    /// framework. `requests.get("/x")` n'est pas une route.
    Other,
    /// Un paramètre, un import d'un module local, le résultat d'une fabrique.
    Unknown,
}

/// Les modules, de la bibliothèque standard ou de clients et caches connus, dont un objet n'est
/// jamais une application web.
const NON_WEB_MODULES: &[&str] = &[
    "requests",
    "httpx",
    "urllib",
    "urllib3",
    "http",
    "socket",
    "json",
    "collections",
    "functools",
    "itertools",
    "asyncio",
    "os",
    "sys",
    "re",
    "typing",
    "cachetools",
    "redis",
    "diskcache",
    "responses",
    "respx",
    "httpretty",
    "requests_mock",
    "pytest",
    "unittest",
    "logging",
    "pathlib",
    "subprocess",
    "shutil",
    "time",
    "datetime",
    "threading",
    "queue",
    "sqlite3",
];

/// Les constructeurs de conteneurs de la bibliothèque standard.
const CONTAINERS: &[&str] = &["dict", "list", "set", "tuple", "frozenset", "str", "bytes"];

impl<'t> Ctx<'t> {
    /// La variable a été construite par une classe de `rest_framework` (`DefaultRouter()`).
    fn is_drf_router(&self, receiver: Node<'t>) -> bool {
        key(receiver, self.source).is_some_and(|k| self.drf.contains(&k))
    }

    fn route_origin(&self, receiver: Node<'t>) -> Origin {
        match self.value_of(receiver) {
            Value::Known(Var::Web(library)) => Origin::Framework(library),
            Value::Known(_) => Origin::Other,
            Value::Param => Origin::Unknown,
            Value::Unknown if self.proven_other(receiver) => Origin::Other,
            Value::Unknown => Origin::Unknown,
        }
    }

    /// L'expression est prouvée étrangère à un framework web: un littéral, un conteneur, un objet
    /// d'un module de la liste, ou une variable déjà classée ainsi.
    pub(super) fn proven_other(&self, node: Node<'t>) -> bool {
        match node.kind() {
            "dictionary"
            | "list"
            | "set"
            | "tuple"
            | "string"
            | "concatenated_string"
            | "integer"
            | "float"
            | "true"
            | "false"
            | "none"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension" => true,
            "call" => node.child_by_field_name("function").is_some_and(|f| {
                self.text(f) == "dict" && f.kind() == "identifier"
                    || CONTAINERS.contains(&self.text(f)) && f.kind() == "identifier"
                    || self.foreign(f)
            }),
            "identifier" | "attribute" => {
                self.foreign(node)
                    || key(node, self.source).is_some_and(|k| self.others.contains(&k))
            }
            _ => false,
        }
    }

    /// Le nom vient d'un import d'un module de `NON_WEB_MODULES`.
    fn foreign(&self, node: Node<'t>) -> bool {
        self.qualify(node)
            .is_some_and(|q| NON_WEB_MODULES.contains(&head(&q)))
    }

    /// `urlpatterns`, ou une liste de motifs que le fichier monte par son nom (`path('api/',
    /// (api_patterns, 'api', 'api'))`): ce que chaque ajout y met doit se lire.
    fn is_pattern_list(&self, name: &str) -> bool {
        name == "urlpatterns" || self.django_lists.contains(name)
    }

    /// `urlpatterns = [...]` ou `urlpatterns += [...]` (et de même pour une liste montée):
    /// chaque entrée doit être un appel `path`, `re_path` ou `include` de Django, sinon la liste
    /// n'est pas énumérable.
    pub(super) fn urlpatterns(&mut self, node: Node<'t>) {
        if !self.imports.has("django") {
            return;
        }
        let Some(name) = node
            .child_by_field_name("left")
            .and_then(|l| key(l, self.source))
            .filter(|k| self.is_pattern_list(k))
        else {
            return;
        };
        if let Some(right) = node.child_by_field_name("right") {
            self.urlpattern_items(right, &name);
        }
    }

    /// Les entrées d'un ajout à une liste de motifs: une liste littérale d'appels, ou un seul
    /// appel.
    fn urlpattern_items(&mut self, node: Node<'t>, name: &str) {
        self.urlpattern_items_at(node, name, 0);
    }

    fn urlpattern_items_at(&mut self, node: Node<'t>, name: &str, depth: usize) {
        match node.kind() {
            "list" if depth < super::ast::MAX_DEPTH => {
                for item in named_children(node) {
                    if item.kind() != "comment" {
                        self.urlpattern_items_at(item, name, depth + 1);
                    }
                }
            }
            "call" if self.is_django_route(node) => {}
            _ => self.unresolved(
                Family::Route,
                line(node),
                format!("{name} is not built from a literal list of path() calls"),
            ),
        }
    }

    fn is_django_route(&self, call: Node<'t>) -> bool {
        call.child_by_field_name("function")
            .and_then(|f| self.qualify(f))
            .is_some_and(|q| {
                head(&q) == "django" && matches!(last(&q), "path" | "re_path" | "url" | "include")
            })
    }

    /// `urlpatterns.append(path(...))`, `urlpatterns.extend([...])`; toute autre méthode qui
    /// change la liste (`remove`, `pop`, `clear`, `sort`...) est un site: les routes listées ne
    /// sont peut-être plus servies.
    pub(super) fn urlpatterns_call(&mut self, call: Node<'t>, receiver: Node<'t>, method: &str) {
        let Some(name) = key(receiver, self.source)
            .filter(|k| receiver.kind() == "identifier" && self.is_pattern_list(k))
        else {
            return;
        };
        if !self.imports.has("django") {
            return;
        }
        match method {
            "append" | "extend" | "insert" => {
                let args = Args::read(call, self.source);
                match args.positional.last() {
                    Some(item) if !args.splat => self.urlpattern_items(*item, &name),
                    _ => self.unresolved(
                        Family::Route,
                        line(call),
                        format!("{name} is not built from a literal list of path() calls"),
                    ),
                }
            }
            // Des lectures.
            "copy" | "index" | "count" => {}
            _ => self.unresolved(
                Family::Route,
                line(call),
                format!("{name}.{method}() changes the patterns; the routes it serves are not enumerated"),
            ),
        }
    }

    /// Une liste de motifs nommée ailleurs que dans une forme lue (affectation, ajout, méthode,
    /// inclusion par Django, lecture): passée à une fonction, rendue, copiée dans un autre nom,
    /// elle peut gagner ou perdre des motifs qu'on ne voit pas.
    pub(super) fn django_list_reference(&mut self, node: Node<'t>) {
        if node.kind() != "identifier"
            || !self.imports.has("django")
            || !self.is_pattern_list(self.text(node))
        {
            return;
        }
        let name = self.text(node).to_string();
        // Un identifiant qui ne désigne pas la liste: `x.urlpatterns`, `f(urlpatterns=...)`,
        // un paramètre, un import, `global urlpatterns`.
        if let Some(p) = node.parent() {
            let named = |field: &str| {
                p.child_by_field_name(field)
                    .is_some_and(|n| n.id() == node.id())
            };
            let elsewhere = match p.kind() {
                "attribute" => named("attribute"),
                "keyword_argument" | "function_definition" | "class_definition" => named("name"),
                "parameters" | "default_parameter" | "typed_parameter" | "dotted_name"
                | "aliased_import" | "global_statement" | "nonlocal_statement" => true,
                _ => false,
            };
            if elsewhere {
                return;
            }
        }
        let mut child = node;
        let mut parent = node.parent();
        // Remonte les expressions qui composent une valeur (`a + b`, `[*a]`, `(a)`).
        while let Some(p) = parent {
            if matches!(
                p.kind(),
                "binary_operator" | "list" | "list_splat" | "parenthesized_expression"
            ) {
                child = p;
                parent = p.parent();
            } else {
                break;
            }
        }
        let Some(parent) = parent else {
            return;
        };
        let is = |field: &str| {
            parent
                .child_by_field_name(field)
                .is_some_and(|n| n.id() == child.id())
        };
        let direct = child.id() == node.id();
        let consumed = match parent.kind() {
            // La cible: `urlpatterns = ...`, `urlpatterns += ...`.
            "assignment" | "augmented_assignment" if is("left") => direct,
            // La valeur d'une affectation à une liste de motifs: l'affectation a son site.
            "assignment" | "augmented_assignment" if is("right") => parent
                .child_by_field_name("left")
                .and_then(|l| key(l, self.source))
                .is_some_and(|k| self.is_pattern_list(&k)),
            // `urlpatterns.append(...)`: la méthode est lue par `urlpatterns_call`.
            "attribute" if direct && is("object") => parent.parent().is_some_and(|c| {
                c.kind() == "call" && {
                    c.child_by_field_name("function")
                        .is_some_and(|f| f.id() == parent.id())
                }
            }),
            // `urlpatterns[i]` se lit; `urlpatterns[i] = x` change la liste.
            "subscript" if direct => !parent.parent().is_some_and(|a| {
                matches!(
                    a.kind(),
                    "assignment" | "augmented_assignment" | "delete_statement"
                ) && a
                    .child_by_field_name("left")
                    .is_none_or(|l| l.id() == parent.id())
            }),
            // `for p in urlpatterns`, `p in urlpatterns`.
            "for_statement" | "for_in_clause" if is("right") => direct,
            "comparison_operator" => direct,
            // Un argument d'un appel de Django (`path('api/', (api, 'a', 'a'))`) ou d'une lecture.
            "argument_list" | "tuple" | "keyword_argument" => {
                let call = std::iter::successors(Some(parent), |n| n.parent())
                    .take(3)
                    .find(|n| n.kind() == "call");
                call.is_some_and(|c| {
                    self.is_django_route(c)
                        || c.child_by_field_name("function").is_some_and(|f| {
                            f.kind() == "identifier"
                                && matches!(
                                    self.text(f),
                                    "len"
                                        | "print"
                                        | "repr"
                                        | "str"
                                        | "bool"
                                        | "enumerate"
                                        | "iter"
                                )
                        })
                })
            }
            _ => false,
        };
        if !consumed {
            self.unresolved(
                Family::Route,
                line(node),
                format!(
                    "{name} is used where its patterns may change; the routes added or removed there are not enumerated"
                ),
            );
        }
    }
}
