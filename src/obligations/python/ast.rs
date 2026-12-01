//! Petits outils sur l'arbre tree-sitter de Python: imports, littéraux, arguments d'appel.

use std::collections::{BTreeMap, HashMap};

use tree_sitter::Node;

use crate::lang::syntax::{named_children, text, walk};

/// Les noms qu'un `from m import *` lie et que le détecteur lit, pour les modules de la
/// bibliothèque standard dont il connaît les exports (`__all__` de Python 3.13, ou les noms publics
/// d'un module sans `__all__` comme `sys` et `posix`).
pub(super) const STAR_NAMES: &[(&str, &[&str])] = &[
    (
        "os",
        &[
            "environ",
            "environb",
            "getenv",
            "getenvb",
            "get_exec_path",
            "system",
            "popen",
            "path",
            "putenv",
            "unsetenv",
        ],
    ),
    (
        "posix",
        &["environ", "environb", "system", "putenv", "unsetenv"],
    ),
    ("nt", &["environ", "system", "putenv", "unsetenv"]),
    ("sys", &["argv"]),
    ("os.path", &["expandvars", "expanduser"]),
    ("posixpath", &["expandvars", "expanduser"]),
    ("ntpath", &["expandvars", "expanduser"]),
    (
        "subprocess",
        &[
            "run",
            "Popen",
            "call",
            "check_call",
            "check_output",
            "getoutput",
            "getstatusoutput",
        ],
    ),
    ("getpass", &["getuser"]),
    (
        "tempfile",
        &[
            "gettempdir",
            "gettempdirb",
            "mkstemp",
            "mkdtemp",
            "mktemp",
            "TemporaryFile",
            "NamedTemporaryFile",
            "SpooledTemporaryFile",
            "TemporaryDirectory",
        ],
    ),
    ("shutil", &["get_terminal_size", "which"]),
    ("webbrowser", &["open", "open_new", "open_new_tab", "get"]),
    ("gettext", &["find", "translation", "install"]),
    ("locale", &["getdefaultlocale", "setlocale"]),
    ("pathlib", &["Path", "PosixPath", "WindowsPath"]),
];

/// Ce que les `import` d'un fichier lient: nom local vers nom qualifié.
#[derive(Default)]
pub(super) struct Imports {
    names: HashMap<String, String>,
    /// Le module de tête de chaque import, avec la ligne du premier.
    modules: BTreeMap<String, u32>,
    /// Les `from m import *`: le module tel qu'écrit (points d'un import relatif compris) et la
    /// ligne.
    pub(super) stars: Vec<(String, u32)>,
}

impl Imports {
    pub(super) fn read(root: Node, source: &str) -> Self {
        let mut imports = Self::default();
        walk(root, |node| match node.kind() {
            "import_statement" => imports.plain(node, source),
            "import_from_statement" => imports.from(node, source),
            _ => {}
        });
        imports
    }

    /// `import a.b` lie `a`; `import a.b as c` lie `c` à `a.b`.
    fn plain(&mut self, node: Node, source: &str) {
        let mut cursor = node.walk();
        for item in node.children_by_field_name("name", &mut cursor) {
            let (module, alias) = split_alias(item, source);
            let head = module.split('.').next().unwrap_or_default().to_string();
            self.modules.entry(head.clone()).or_insert(row(node));
            match alias {
                Some(alias) => self.names.insert(alias, module),
                None => self.names.insert(head.clone(), head),
            };
        }
    }

    /// `from a.b import c as d` lie `d` à `a.b.c`.
    fn from(&mut self, node: Node, source: &str) {
        let Some(module) = node.child_by_field_name("module_name") else {
            return;
        };
        let module = compact(text(module, source));
        if !module.starts_with('.') {
            let head = module.split('.').next().unwrap_or_default().to_string();
            self.modules.entry(head).or_insert(row(node));
        }
        let mut cursor = node.walk();
        for item in node.children_by_field_name("name", &mut cursor) {
            let (name, alias) = split_alias(item, source);
            let local = alias.unwrap_or_else(|| name.clone());
            self.names.insert(local, format!("{module}.{name}"));
        }
        // `from os import *`: les noms que le détecteur lit sont liés comme par un import nommé.
        if named_children(node)
            .iter()
            .any(|c| c.kind() == "wildcard_import")
        {
            if let Some((_, names)) = STAR_NAMES.iter().find(|(m, _)| *m == module) {
                for name in *names {
                    self.names
                        .insert((*name).to_string(), format!("{module}.{name}"));
                }
            }
            self.stars.push((module, row(node)));
        }
    }

    /// La ligne du premier import dont le module de tête est `module`.
    pub(super) fn line_of(&self, module: &str) -> Option<u32> {
        self.modules.get(module).copied()
    }

    /// Les modules de tête importés en absolu, avec la ligne du premier import.
    pub(super) fn modules(&self) -> impl Iterator<Item = (&str, u32)> {
        self.modules.iter().map(|(m, l)| (m.as_str(), *l))
    }

    /// Le nom qualifié qu'un nom local désigne par un import.
    pub(super) fn resolve(&self, local: &str) -> Option<&str> {
        self.names.get(local).map(String::as_str)
    }

    pub(super) fn has(&self, module: &str) -> bool {
        self.modules.contains_key(module)
    }

    /// Le nom qualifié qu'une expression désigne grâce aux imports: `o.environ` donne
    /// `os.environ` après `import os as o`. `None` pour tout ce qui ne vient pas d'un import.
    pub(super) fn qualify(&self, node: Node, source: &str) -> Option<String> {
        let (base, names) = chain(node, source)?;
        let mut qualified = self.names.get(base)?.clone();
        for name in names.iter().rev() {
            qualified.push('.');
            qualified.push_str(name);
        }
        Some(qualified)
    }
}

/// La profondeur au-delà de laquelle une chaîne d'attributs ou de parenthèses n'est plus lue:
/// aucun programme réel n'écrit `a.b.c` sur plus de quelques niveaux, et une chaîne de milliers de
/// niveaux ne doit ni faire déborder la pile ni coûter un temps quadratique.
pub(super) const MAX_DEPTH: usize = 64;

/// La base d'une chaîne `a.b.c` et ses attributs, du plus externe au plus interne; `None` si la
/// chaîne n'est pas faite d'identifiants ou dépasse `MAX_DEPTH`.
fn chain<'a>(node: Node, source: &'a str) -> Option<(&'a str, Vec<&'a str>)> {
    let mut names = Vec::new();
    let mut current = node;
    loop {
        match current.kind() {
            "identifier" => return Some((text(current, source), names)),
            "attribute" if names.len() < MAX_DEPTH => {
                names.push(text(current.child_by_field_name("attribute")?, source));
                current = current.child_by_field_name("object")?;
            }
            _ => return None,
        }
    }
}

fn row(node: Node) -> u32 {
    crate::lang::syntax::line(node)
}

fn compact(name: &str) -> String {
    name.chars().filter(|c| !c.is_whitespace()).collect()
}

/// Le nom pointé d'un import et son alias éventuel.
fn split_alias(item: Node, source: &str) -> (String, Option<String>) {
    if item.kind() == "aliased_import" {
        let name = item
            .child_by_field_name("name")
            .map_or_else(String::new, |n| compact(text(n, source)));
        let alias = item
            .child_by_field_name("alias")
            .map(|a| text(a, source).to_string());
        (name, alias)
    } else {
        (compact(text(item, source)), None)
    }
}

/// Le dernier segment d'un nom qualifié: `flask.app.Flask` donne `Flask`.
pub(super) fn last(qualified: &str) -> &str {
    qualified.rsplit('.').next().unwrap_or(qualified)
}

/// Le premier segment d'un nom qualifié: `flask.app.Flask` donne `flask`.
pub(super) fn head(qualified: &str) -> &str {
    qualified.split('.').next().unwrap_or(qualified)
}

/// La valeur d'un littéral chaîne sans interpolation ni préfixe `b`; `None` sinon.
pub(super) fn literal_string(node: Node, source: &str) -> Option<String> {
    let mut node = node;
    for _ in 0..MAX_DEPTH {
        if node.kind() != "parenthesized_expression" {
            break;
        }
        node = *named_children(node).first()?;
    }
    match node.kind() {
        "string" => string_body(node, source),
        "concatenated_string" => named_children(node)
            .into_iter()
            .filter(|n| n.kind() != "comment")
            .map(|n| string_body(n, source))
            .collect(),
        _ => None,
    }
}

/// Le nom d'une variable d'environnement: un littéral chaîne, ou un littéral d'octets ASCII sans
/// échappement (`b"HOME"`, clé de `os.environb`). `None` sinon.
pub(super) fn literal_name(node: Node, source: &str) -> Option<String> {
    literal_string(node, source).or_else(|| literal_bytes(node, source))
}

fn literal_bytes(node: Node, source: &str) -> Option<String> {
    if node.kind() != "string"
        || named_children(node)
            .iter()
            .any(|c| c.kind() == "interpolation")
    {
        return None;
    }
    let raw = text(node, source);
    let start = raw.find(['"', '\''])?;
    if !raw[..start].contains(['b', 'B']) {
        return None;
    }
    let body = &raw[start..];
    let quote = if body.starts_with("\"\"\"") || body.starts_with("'''") {
        3
    } else {
        1
    };
    let inner = body.get(quote..body.len().checked_sub(quote)?)?;
    (inner.is_ascii() && !inner.contains('\\')).then(|| inner.to_string())
}

fn string_body(node: Node, source: &str) -> Option<String> {
    if node.kind() != "string"
        || named_children(node)
            .iter()
            .any(|c| c.kind() == "interpolation")
    {
        return None;
    }
    let raw = text(node, source);
    let start = raw.find(['"', '\''])?;
    if raw[..start].contains(['b', 'B']) {
        return None;
    }
    let body = &raw[start..];
    let quote = if body.starts_with("\"\"\"") || body.starts_with("'''") {
        3
    } else {
        1
    };
    (body.len() >= 2 * quote).then(|| body[quote..body.len() - quote].to_string())
}

/// Les chaînes d'une liste, d'un tuple ou d'un ensemble de littéraux; `None` si un élément n'en
/// est pas un.
pub(super) fn literal_strings(node: Node, source: &str) -> Option<Vec<String>> {
    match node.kind() {
        "list" | "tuple" | "set" => named_children(node)
            .into_iter()
            .filter(|n| n.kind() != "comment")
            .map(|n| literal_string(n, source))
            .collect(),
        _ => literal_string(node, source).map(|s| vec![s]),
    }
}

/// Les arguments d'un appel.
#[derive(Default)]
pub(super) struct Args<'t> {
    pub positional: Vec<Node<'t>>,
    pub keywords: Vec<(String, Node<'t>)>,
    /// Un `*args` ou un `**kwargs` cache peut-être d'autres arguments.
    pub splat: bool,
}

impl<'t> Args<'t> {
    pub(super) fn read(call: Node<'t>, source: &str) -> Self {
        let mut args = Self::default();
        let Some(list) = call.child_by_field_name("arguments") else {
            return args;
        };
        if list.kind() != "argument_list" {
            args.splat = true;
            return args;
        }
        for child in named_children(list) {
            match child.kind() {
                "comment" => {}
                "keyword_argument" => {
                    if let (Some(name), Some(value)) = (
                        child.child_by_field_name("name"),
                        child.child_by_field_name("value"),
                    ) {
                        args.keywords.push((text(name, source).to_string(), value));
                    }
                }
                "list_splat" | "dictionary_splat" => args.splat = true,
                _ => args.positional.push(child),
            }
        }
        args
    }

    pub(super) fn keyword(&self, name: &str) -> Option<Node<'t>> {
        self.keywords
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| *v)
    }

    /// L'argument en position `index` ou, à défaut, le mot-clé `name`.
    pub(super) fn get(&self, index: usize, name: &str) -> Option<Node<'t>> {
        self.positional
            .get(index)
            .copied()
            .or_else(|| self.keyword(name))
    }
}

/// `a` ou `self.parser`: la clé sous laquelle une variable est suivie.
pub(super) fn key(node: Node, source: &str) -> Option<String> {
    let (base, names) = chain(node, source)?;
    let mut key = base.to_string();
    for name in names.iter().rev() {
        key.push('.');
        key.push_str(name);
    }
    Some(key)
}

/// Le nom de la méthode et le receveur d'un appel `receveur.methode(...)`.
pub(super) fn method_call<'t>(call: Node<'t>, source: &str) -> Option<(Node<'t>, String)> {
    let function = call.child_by_field_name("function")?;
    if function.kind() != "attribute" {
        return None;
    }
    let name = text(function.child_by_field_name("attribute")?, source).to_string();
    Some((function.child_by_field_name("object")?, name))
}

/// Un identifiant qui est une référence à une variable, pas un nom d'attribut, de paramètre, de
/// mot-clé ni une partie d'un `import`.
pub(super) fn is_reference(node: Node) -> bool {
    let Some(parent) = node.parent() else {
        return true;
    };
    let is = |field: &str| {
        parent
            .child_by_field_name(field)
            .is_some_and(|n| n.id() == node.id())
    };
    match parent.kind() {
        "attribute" => is("object"),
        "keyword_argument" => is("value"),
        "dotted_name"
        | "aliased_import"
        | "import_statement"
        | "import_from_statement"
        | "parameters"
        | "lambda_parameters"
        | "typed_parameter"
        | "list_splat_pattern"
        | "dictionary_splat_pattern"
        | "function_definition"
        | "class_definition" => false,
        "default_parameter" | "typed_default_parameter" => is("value"),
        _ => true,
    }
}

/// Les noms des paramètres d'une définition de fonction.
pub(super) fn parameter_names(function: Node, source: &str) -> Vec<String> {
    let Some(parameters) = function.child_by_field_name("parameters") else {
        return Vec::new();
    };
    named_children(parameters)
        .into_iter()
        .filter_map(|p| match p.kind() {
            "identifier" => Some(text(p, source).to_string()),
            "typed_parameter" => named_children(p)
                .into_iter()
                .find(|c| c.kind() == "identifier")
                .map(|c| text(c, source).to_string()),
            "default_parameter" | "typed_default_parameter" => p
                .child_by_field_name("name")
                .map(|c| text(c, source).to_string()),
            _ => None,
        })
        .collect()
}

/// La définition de fonction qui contient `node`, la plus proche d'abord.
///
/// `Node::parent` coûte la profondeur du nœud: on ne remonte donc que `MAX_ANCESTORS` niveaux, ce
/// qui laisse largement de la place au code réel et borne le coût d'une chaîne de milliers de
/// niveaux.
pub(super) fn enclosing_functions(node: Node) -> impl Iterator<Item = Node> {
    std::iter::successors(node.parent(), |n| n.parent())
        .take(MAX_ANCESTORS)
        .filter(|n| n.kind() == "function_definition")
}

/// Combien d'ancêtres on regarde au plus pour trouver la fonction qui contient un nœud.
const MAX_ANCESTORS: usize = 256;
