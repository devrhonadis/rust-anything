//! Lecture d'un fichier TS/JS pour le registre: tout ce qu'il exporte et nomme, ce qu'il exporte
//! sans pouvoir le nommer, et chaque `throw` avec la fonction qui le contient.
//!
//! Les fonctions exportées viennent de `exported_functions` (une seule source de vérité avec le
//! pont); le reste (valeurs, énumérations, classes, espaces de noms, `export default`, ré-exports,
//! CommonJS) vient de l'AST lu ici, en un seul passage pour les exports et un seul pour le reste.

use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression, Class,
    ClassElement, Declaration, ExportAllDeclaration, ExportDefaultDeclaration,
    ExportDefaultDeclarationKind, ExportFromDeclaration, Expression, Function, IdentifierReference,
    MethodDefinition, MethodDefinitionKind, ObjectExpression, ObjectProperty, ObjectPropertyKind,
    PropertyDefinition, PropertyKey, Statement, StaticMemberExpression, TSAccessibility,
    TSNamespaceDeclaration, TSNamespaceDeclarationBody, ThrowStatement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_parser::Parser;
use oxc_span::{GetSpan, SourceType};
use oxc_syntax::scope::ScopeFlags;
use regex::Regex;

use super::facts::{FileFacts, Lines, MAX_DEPTH, Named, Raise, collapse, dedupe_last, normalize};

/// Les extensions qu'un import relatif peut omettre ou réécrire (`./x.js` pour `x.ts`).
const EXTENSIONS: [&str; 8] = ["ts", "tsx", "mts", "cts", "js", "jsx", "mjs", "cjs"];

static EXTENSION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\.(?:[cm]?[jt]s|[jt]sx)$").expect("valid regex"));

/// Les chemins que `specifier`, écrit dans `file`, peut désigner: tel quel, avec une extension
/// ajoutée ou réécrite, ou comme dossier à `index`. Vide quand il sortirait de la racine.
pub(super) fn candidates(file: &str, specifier: &str) -> Vec<String> {
    let dir = file.rsplit_once('/').map_or("", |(d, _)| d);
    match normalize(&format!("{dir}/{specifier}")) {
        Some(base) => expand(&base),
        None => Vec::new(),
    }
}

/// Les chemins qu'un chemin sans extension, déjà depuis la racine, peut désigner.
pub(super) fn expand(base: &str) -> Vec<String> {
    let base = base.to_string();
    let bare = EXTENSION.replace(&base, "").to_string();
    let mut out = vec![base.clone()];
    for stem in [&base, &bare] {
        for ext in EXTENSIONS {
            out.push(format!("{stem}.{ext}"));
            out.push(format!("{stem}/index.{ext}"));
        }
    }
    out
}

/// Le fichier inventorié (`known`) vers lequel pointe `specifier`, écrit depuis `file`.
pub(super) fn resolves(file: &str, specifier: &str, known: &HashSet<String>) -> bool {
    candidates(file, specifier)
        .iter()
        .any(|c| known.contains(c))
}

fn is_relative(specifier: &str) -> bool {
    specifier.starts_with("./") || specifier.starts_with("../")
}

/// Emboîtement de parenthèses, crochets et accolades au-delà duquel un fichier n'est pas donné au
/// parseur: un niveau y coûte plus de pile que l'octet qui l'ouvre n'en réserve (`on_stack_for`).
const MAX_BRACKET_NESTING: usize = 1000;

/// La ligne où les parenthèses, crochets et accolades ouverts dépassent `MAX_BRACKET_NESTING`.
/// Une estimation qui compte aussi ceux des chaînes et des commentaires: se tromper ainsi ne coûte
/// qu'un site de trop, jamais un fichier lu à moitié. Les chevrons ne comptent pas: `a < b` n'en
/// ferme aucun, et un fichier ordinaire dépasserait la limite à force de comparaisons.
fn nests_too_deep(source: &str) -> Option<u32> {
    let mut depth = 0usize;
    let mut line = 1u32;
    for byte in source.bytes() {
        match byte {
            b'\n' => line += 1,
            b'(' | b'[' | b'{' => {
                depth += 1;
                if depth > MAX_BRACKET_NESTING {
                    return Some(line);
                }
            }
            b')' | b']' | b'}' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    None
}

/// Ce que `read` sait d'un fichier TS/JS.
pub(super) fn read(path: &str, source: &str) -> FileFacts {
    // Le parseur descend récursivement: un fichier dont les crochets s'emboîtent trop profond
    // ferait déborder la pile avant que ce lecteur ne voie un seul nœud.
    if let Some(line) = nests_too_deep(source) {
        return FileFacts {
            unreadable: vec![(
                line,
                format!(
                    "the file nests brackets deeper than {MAX_BRACKET_NESTING} levels: it is not read"
                ),
            )],
            ..FileFacts::default()
        };
    }
    super::facts::on_stack_for(source, &|| read_file(path, source))
}

fn read_file(path: &str, source: &str) -> FileFacts {
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let allocator = Allocator::default();
    let ret = Parser::new(&allocator, source, source_type).parse();
    let lines = Lines::new(source);

    let functions: Vec<Named> = super::super::ts::exports::exported_functions(path, source)
        .into_iter()
        .map(|f| Named::new(f.name, f.line, None))
        .collect();
    let function_names: HashSet<String> = functions.iter().map(|f| f.name.clone()).collect();

    let mut module = Module {
        lines: &lines,
        functions: &function_names,
        locals: HashMap::new(),
        named: Vec::new(),
        unresolved: Vec::new(),
        relative: Vec::new(),
    };
    module.collect_locals(&ret.program.body);
    for statement in &ret.program.body {
        module.statement(statement);
    }

    let top_expressions: HashSet<(u32, u32)> = ret
        .program
        .body
        .iter()
        .filter_map(|s| match s {
            Statement::ExpressionStatement(e) => {
                Some((e.expression.span().start, e.expression.span().end))
            }
            _ => None,
        })
        .collect();
    let mut walk = Walk {
        source,
        lines: &lines,
        top_expressions,
        handled: HashSet::new(),
        named: Vec::new(),
        unresolved: Vec::new(),
        raises: Vec::new(),
        owners: Vec::new(),
        classes: Vec::new(),
        pending: None,
        depth: 0,
        unreadable: Vec::new(),
    };
    walk.visit_program(&ret.program);

    // Une affectation CommonJS lue ici remplace ce que `exported_functions` en dit: elle donne la
    // ligne de l'affectation et, pour une réaffectation, la dernière l'emporte.
    let commonjs: HashSet<&str> = walk.named.iter().map(|n| n.name.as_str()).collect();
    let mut named: Vec<Named> = functions
        .into_iter()
        .filter(|f| !commonjs.contains(f.name.as_str()))
        .collect();
    named.extend(module.named);
    named.extend(walk.named);
    let mut unresolved = module.unresolved;
    unresolved.extend(walk.unresolved);
    FileFacts {
        parse_errors: ret.diagnostics.len(),
        named: dedupe_last(named),
        unresolved,
        relative_reexports: module.relative,
        raises: walk.raises,
        unreadable: walk.unreadable,
    }
}

/// Un nom déclaré au niveau du fichier, pour résoudre `export { x }`.
enum Local<'p, 'a> {
    Class(&'p Class<'a>),
    Value,
    Enum,
    Function,
}

/// Les exports de la forme `export ...` du niveau du fichier.
struct Module<'p, 'a, 'm> {
    lines: &'m Lines,
    /// Les fonctions que `exported_functions` a déjà listées.
    functions: &'m HashSet<String>,
    locals: HashMap<String, Local<'p, 'a>>,
    named: Vec<Named>,
    unresolved: Vec<(u32, String)>,
    relative: Vec<(u32, String)>,
}

/// Les noms qu'un motif de liaison déclare. `false` quand le motif est plus profond que la borne:
/// les noms du dessous ne sont pas lus.
fn binding_names(pattern: &BindingPattern, out: &mut Vec<String>, depth: usize) -> bool {
    if depth >= MAX_DEPTH {
        return false;
    }
    let mut complete = true;
    match pattern {
        BindingPattern::BindingIdentifier(id) => out.push(id.name.to_string()),
        BindingPattern::ObjectPattern(object) => {
            for property in &object.properties {
                complete &= binding_names(&property.value, out, depth + 1);
            }
            if let Some(rest) = &object.rest {
                complete &= binding_names(&rest.argument, out, depth + 1);
            }
        }
        BindingPattern::ArrayPattern(array) => {
            for element in array.elements.iter().flatten() {
                complete &= binding_names(element, out, depth + 1);
            }
            if let Some(rest) = &array.rest {
                complete &= binding_names(&rest.argument, out, depth + 1);
            }
        }
        BindingPattern::AssignmentPattern(assignment) => {
            complete &= binding_names(&assignment.left, out, depth + 1);
        }
    }
    complete
}

fn is_function_value(init: Option<&Expression>) -> bool {
    matches!(
        init,
        Some(Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_))
    )
}

/// Le nom d'une clé écrite en toutes lettres, `None` pour une clé calculée.
fn static_key(key: &PropertyKey) -> Option<String> {
    key.static_name()
        .and_then(|n| n.as_str().map(str::to_string))
}

impl<'p, 'a> Module<'p, 'a, '_> {
    fn collect_locals(&mut self, body: &'p [Statement<'a>]) {
        for statement in body {
            match statement {
                Statement::ClassDeclaration(c) => {
                    if let Some(id) = &c.id {
                        self.locals.insert(id.name.to_string(), Local::Class(c));
                    }
                }
                Statement::VariableDeclaration(v) => {
                    for declarator in &v.declarations {
                        let mut names = Vec::new();
                        binding_names(&declarator.id, &mut names, 0);
                        for name in names {
                            self.locals.insert(name, Local::Value);
                        }
                    }
                }
                Statement::TSEnumDeclaration(e) => {
                    self.locals.insert(e.id.name.to_string(), Local::Enum);
                }
                Statement::FunctionDeclaration(f) => {
                    if let Some(id) = &f.id {
                        self.locals.insert(id.name.to_string(), Local::Function);
                    }
                }
                _ => {}
            }
        }
    }

    fn push(&mut self, name: String, line: u32, detail: Option<&str>) {
        self.named.push(Named::new(name, line, detail));
    }

    fn unresolve(&mut self, line: u32, reason: String) {
        self.unresolved.push((line, reason));
    }

    fn statement(&mut self, statement: &'p Statement<'a>) {
        let line = self.lines.at(statement.span().start);
        match statement {
            Statement::ExportDeclaration(e) => self.declaration(&e.declaration, "", true, line),
            Statement::ExportNamedDeclaration(e) if !e.export_kind.is_type() => {
                for spec in e.specifiers.iter().filter(|s| !s.export_kind.is_type()) {
                    self.listed(&spec.local.name(), &spec.exported.name(), line);
                }
            }
            Statement::ExportFromDeclaration(e) if !e.export_kind.is_type() => {
                self.reexport_named(e, line);
            }
            Statement::ExportAllDeclaration(e) if !e.export_kind.is_type() => self.all(e, line),
            Statement::ExportDefaultDeclaration(e) => self.default(e, line),
            Statement::TSExportAssignment(e) => match &e.expression {
                Expression::Identifier(id) => {
                    self.push(
                        "default".into(),
                        line,
                        Some(&format!("export = {}", id.name)),
                    );
                }
                Expression::FunctionExpression(_)
                | Expression::ArrowFunctionExpression(_)
                | Expression::ClassExpression(_)
                | Expression::ObjectExpression(_) => {
                    self.push("default".into(), line, Some("export ="));
                }
                _ => self.unresolve(
                    line,
                    "`export =` of an expression the scan cannot read".into(),
                ),
            },
            // Types seulement, ou des imports: aucune surface à l'exécution.
            Statement::ExportNamedDeclaration(_)
            | Statement::ExportFromDeclaration(_)
            | Statement::ExportAllDeclaration(_)
            | Statement::TSNamespaceExportDeclaration(_)
            | Statement::ImportDeclaration(_) => {}
            // Une forme d'export qu'on ne connaît pas ne disparaît pas en silence.
            other if other.as_module_declaration().is_some() => {
                self.unresolve(line, "a module declaration the scan does not handle".into());
            }
            // Une instruction qui n'est pas une déclaration de module n'exporte rien par cette
            // voie; les exports CommonJS qu'elle contient sont lus par `Walk`.
            _ => {}
        }
    }

    /// `export { local as exported }`.
    fn listed(&mut self, local: &str, exported: &str, line: u32) {
        if self.functions.contains(exported) {
            return;
        }
        match self.locals.get(local) {
            Some(Local::Class(class)) => {
                let class: &Class = class;
                self.class(class, exported, line);
            }
            Some(Local::Enum) => self.push(exported.to_string(), line, Some("enum")),
            Some(Local::Value) => self.push(exported.to_string(), line, Some("value")),
            Some(Local::Function) => self.push(exported.to_string(), line, None),
            None => self.push(exported.to_string(), line, Some("binding")),
        }
    }

    fn reexport_named(&mut self, e: &ExportFromDeclaration, line: u32) {
        let source = e.source.value.display().to_string();
        for spec in e.specifiers.iter().filter(|s| !s.export_kind.is_type()) {
            let (local, exported) = (
                spec.local.name().to_string(),
                spec.exported.name().to_string(),
            );
            self.push(
                exported,
                line,
                Some(&format!("re-export of {local} from '{source}'")),
            );
        }
    }

    fn all(&mut self, e: &ExportAllDeclaration, line: u32) {
        let source = e.source.value.display().to_string();
        match (&e.exported, is_relative(&source)) {
            (Some(ns), _) => self.unresolve(
                line,
                format!(
                    "`export * as {} from '{source}'` re-exports names this scan does not list",
                    ns.name()
                ),
            ),
            (None, true) => self.relative.push((line, source)),
            (None, false) => self.unresolve(
                line,
                format!("`export * from '{source}'` re-exports names this scan does not list"),
            ),
        }
    }

    fn default(&mut self, e: &ExportDefaultDeclaration, line: u32) {
        match &e.declaration {
            ExportDefaultDeclarationKind::FunctionDeclaration(f) => {
                let local = f.id.as_ref().map(|i| i.name.to_string());
                self.named.push(Named {
                    name: "default".into(),
                    line,
                    detail: local,
                });
            }
            ExportDefaultDeclarationKind::ClassDeclaration(class) => {
                let local = class.id.as_ref().map(|i| i.name.to_string());
                self.named.push(Named {
                    name: "default".into(),
                    line,
                    detail: local,
                });
                let before = self.named.len();
                self.class_members(class, "default");
                debug_assert!(self.named.len() >= before);
            }
            // Une interface est un type: rien à l'exécution.
            ExportDefaultDeclarationKind::TSInterfaceDeclaration(_) => {}
            other => {
                let local = match other.as_expression() {
                    Some(Expression::Identifier(id)) => Some(id.name.to_string()),
                    _ => None,
                };
                self.named.push(Named {
                    name: "default".into(),
                    line,
                    detail: local,
                });
            }
        }
    }

    /// Une déclaration exportée. `top`: au niveau du fichier, où `exported_functions` a déjà listé
    /// les fonctions; dans un espace de noms, c'est ici qu'on les liste.
    fn declaration(&mut self, declaration: &Declaration, prefix: &str, top: bool, line: u32) {
        match declaration {
            Declaration::VariableDeclaration(v) if !v.declare => {
                for declarator in &v.declarations {
                    let mut names = Vec::new();
                    if !binding_names(&declarator.id, &mut names, 0) {
                        self.unresolve(line, "a binding pattern nested too deeply to read".into());
                    }
                    let function = is_function_value(declarator.init.as_ref())
                        && matches!(declarator.id, BindingPattern::BindingIdentifier(_));
                    if function && top {
                        continue;
                    }
                    let detail = if function { None } else { Some("value") };
                    for name in names {
                        self.push(format!("{prefix}{name}"), line, detail);
                    }
                }
            }
            Declaration::FunctionDeclaration(f) if !top && !f.declare && f.body.is_some() => {
                if let Some(id) = &f.id {
                    self.push(format!("{prefix}{}", id.name), line, None);
                }
            }
            Declaration::ClassDeclaration(c) if !c.declare => {
                if let Some(id) = &c.id {
                    self.class(c, &format!("{prefix}{}", id.name), line);
                }
            }
            Declaration::TSEnumDeclaration(e) if !e.declare => {
                self.push(format!("{prefix}{}", e.id.name), line, Some("enum"));
            }
            Declaration::TSNamespaceDeclaration(ns) if !ns.declare => {
                self.namespace(ns, prefix, line);
            }
            Declaration::TSImportEqualsDeclaration(_) => {
                self.unresolve(line, "`export import` alias is not listed".into());
            }
            // Déclarations ambiantes, types: pas de surface à l'exécution. Les formes sont citées
            // une à une pour qu'une variante ajoutée à `Declaration` casse la compilation.
            Declaration::VariableDeclaration(_)
            | Declaration::FunctionDeclaration(_)
            | Declaration::ClassDeclaration(_)
            | Declaration::TSEnumDeclaration(_)
            | Declaration::TSNamespaceDeclaration(_)
            | Declaration::TSTypeAliasDeclaration(_)
            | Declaration::TSInterfaceDeclaration(_)
            | Declaration::TSExternalModuleDeclaration(_)
            | Declaration::TSGlobalDeclaration(_) => {}
        }
    }

    fn namespace(&mut self, ns: &TSNamespaceDeclaration, prefix: &str, line: u32) {
        // La profondeur d'un espace de noms se lit dans son préfixe pointé.
        if prefix.matches('.').count() >= MAX_DEPTH {
            self.unresolve(line, "namespaces nested too deeply to read".into());
            return;
        }
        let inner = format!("{prefix}{}.", ns.id.name);
        let before = self.named.len();
        match &ns.body {
            TSNamespaceDeclarationBody::TSModuleBlock(block) => {
                for statement in &block.body {
                    if let Statement::ExportDeclaration(e) = statement {
                        let at = self.lines.at(statement.span().start);
                        self.declaration(&e.declaration, &inner, false, at);
                    }
                }
            }
            TSNamespaceDeclarationBody::TSNamespaceDeclaration(nested) => {
                self.namespace(nested, &inner, line);
            }
        }
        if self.named.len() == before {
            self.push(format!("{prefix}{}", ns.id.name), line, Some("namespace"));
        }
    }

    /// Une classe exportée: ses membres publics, ou la classe elle-même quand elle n'en a pas.
    fn class(&mut self, class: &Class, name: &str, line: u32) {
        let before = self.named.len();
        self.class_members(class, name);
        if self.named.len() == before {
            self.push(name.to_string(), line, Some("class"));
        }
    }

    fn class_members(&mut self, class: &Class, name: &str) {
        for element in &class.body.body {
            match element {
                ClassElement::MethodDefinition(m) => self.method(m, name),
                ClassElement::PropertyDefinition(p) => self.property(p, name),
                ClassElement::AccessorProperty(a) => {
                    if !hidden(&a.key, None) {
                        self.member(&a.key, name, a.span.start, "accessor");
                    }
                }
                // Un bloc `static {}` n'a pas de nom (ce qu'il lève, `Walk` le lit); une
                // signature d'index est un type.
                ClassElement::StaticBlock(_) | ClassElement::TSIndexSignature(_) => {}
            }
        }
    }

    fn method(&mut self, m: &MethodDefinition, class: &str) {
        if hidden(&m.key, m.accessibility) {
            return;
        }
        let kind = match (m.kind, m.r#static) {
            (MethodDefinitionKind::Constructor, _) => {
                let line = self.lines.at(m.span.start);
                self.push(format!("{class}.constructor"), line, Some("constructor"));
                return;
            }
            (MethodDefinitionKind::Get, _) => "getter",
            (MethodDefinitionKind::Set, _) => "setter",
            (MethodDefinitionKind::Method, true) => "static method",
            (MethodDefinitionKind::Method, false) => "method",
        };
        self.member(&m.key, class, m.span.start, kind);
    }

    fn property(&mut self, p: &PropertyDefinition, class: &str) {
        if hidden(&p.key, p.accessibility) {
            return;
        }
        let kind = if p.r#static { "static field" } else { "field" };
        self.member(&p.key, class, p.span.start, kind);
    }

    fn member(&mut self, key: &PropertyKey, class: &str, offset: u32, kind: &str) {
        let line = self.lines.at(offset);
        match static_key(key) {
            Some(name) => self.push(format!("{class}.{name}"), line, Some(kind)),
            None => self.unresolve(line, format!("a computed member name in `{class}`")),
        }
    }
}

/// Un membre privé n'est pas une surface.
fn hidden(key: &PropertyKey, accessibility: Option<TSAccessibility>) -> bool {
    key.is_private_identifier()
        || matches!(
            accessibility,
            Some(TSAccessibility::Private | TSAccessibility::Protected)
        )
}

/// Le parcours de tout l'AST: les affectations CommonJS à n'importe quelle profondeur et les `throw`.
struct Walk<'s> {
    source: &'s str,
    lines: &'s Lines,
    /// Les expressions qui sont des instructions du niveau du fichier.
    top_expressions: HashSet<(u32, u32)>,
    /// Les références à `exports` ou `module.exports` dont l'usage est compris.
    handled: HashSet<u32>,
    named: Vec<Named>,
    unresolved: Vec<(u32, String)>,
    raises: Vec<Raise>,
    /// Les fonctions nommées englobantes; une fonction anonyme n'en ajoute pas.
    owners: Vec<String>,
    classes: Vec<Option<String>>,
    /// Le nom que la construction qui vient de s'ouvrir donne à la fonction qu'elle contient.
    pending: Option<String>,
    /// Profondeur d'imbrication des expressions, instructions et types déjà descendus.
    depth: usize,
    unreadable: Vec<(u32, String)>,
}

/// Début de l'expression si c'est `exports` ou `module.exports`.
fn exports_ref(e: &Expression) -> Option<u32> {
    match e {
        Expression::Identifier(id) if id.name == "exports" => Some(id.span.start),
        Expression::StaticMemberExpression(m) if is_module_exports(m) => Some(m.span.start),
        _ => None,
    }
}

fn is_module_exports(m: &StaticMemberExpression) -> bool {
    m.property.name == "exports"
        && matches!(&m.object, Expression::Identifier(o) if o.name == "module")
}

fn is_function(e: &Expression) -> bool {
    matches!(
        e,
        Expression::ArrowFunctionExpression(_) | Expression::FunctionExpression(_)
    )
}

/// Le début statique d'un spécificateur calculé est un chemin relatif (`./${name}`, `'./' + x`).
fn relative_head(e: &Expression) -> bool {
    let relative = |s: &str| s.starts_with("./") || s.starts_with("../");
    match e {
        Expression::StringLiteral(s) => relative(&s.value.display().to_string()),
        Expression::TemplateLiteral(t) => t
            .quasis
            .first()
            .is_some_and(|q| relative(q.value.raw.as_str())),
        Expression::BinaryExpression(b) => relative_head(&b.left),
        Expression::ParenthesizedExpression(p) => relative_head(&p.expression),
        _ => false,
    }
}

impl Walk<'_> {
    /// Un arrêt explicite autre qu'un `throw`: `process.exit(2)`, `Promise.reject(...)`,
    /// `ctx.throw(...)`. `exit(0)` et `exit()` sont une sortie normale.
    fn explicit_failure(&mut self, call: &CallExpression) {
        let Expression::StaticMemberExpression(callee) = &call.callee else {
            return;
        };
        let Expression::Identifier(object) = &callee.object else {
            return;
        };
        let fails = match (object.name.as_str(), callee.property.name.as_str()) {
            ("process" | "Deno", "exit") => {
                match call.arguments.first().and_then(Argument::as_expression) {
                    None => false,
                    Some(Expression::NumericLiteral(n)) => n.value != 0.0,
                    Some(_) => true,
                }
            }
            ("Promise", "reject") | ("ctx", "throw") => true,
            _ => false,
        };
        if fails {
            self.raises.push(Raise {
                owner: self.owner(),
                line: self.line(call.span.start),
                statement: self.text(call.span.start, call.span.end),
            });
        }
    }

    fn too_deep(&mut self, offset: u32) {
        // Une seule fois par fichier: le reste du dessous n'est pas lu non plus.
        if !self
            .unreadable
            .iter()
            .any(|(_, r)| r.starts_with("the file nests"))
        {
            let line = self.line(offset);
            self.unreadable.push((
                line,
                format!(
                    "the file nests deeper than {MAX_DEPTH} levels: the part below is not read"
                ),
            ));
        }
    }

    /// Un `import(...)` ou un `require(...)` dont le spécificateur n'est pas une chaîne littérale:
    /// le scanneur d'imports ne le liste pas, donc la fermeture ne le suit pas. Relatif, il charge
    /// un fichier du dépôt; sinon un module que personne ne nomme (greffon, commande chargée par
    /// son nom), qui peut aussi être du dépôt.
    fn computed_import(&mut self, offset: u32, specifier: &Expression) {
        let line = self.line(offset);
        let reason = if relative_head(specifier) {
            "a relative import whose specifier is not a literal: the file it loads is not read"
        } else {
            "an import whose specifier is not a literal: the module it loads is not known"
        };
        self.unreadable.push((line, reason.to_string()));
    }

    fn line(&self, offset: u32) -> u32 {
        self.lines.at(offset)
    }

    fn unresolve(&mut self, offset: u32, reason: &str) {
        let line = self.line(offset);
        self.unresolved.push((line, reason.to_string()));
    }

    /// Un export CommonJS nommé, s'il s'écrit au niveau du fichier.
    fn exported(&mut self, name: String, offset: u32, top: bool) {
        if top {
            let line = self.line(offset);
            self.named.push(Named::new(name, line, Some("commonjs")));
        } else {
            self.unresolve(
                offset,
                &format!("`{name}` is exported inside a function or block"),
            );
        }
    }

    fn properties(&mut self, object: &ObjectExpression, top: bool) {
        for property in &object.properties {
            match property {
                ObjectPropertyKind::ObjectProperty(p) => match static_key(&p.key) {
                    Some(name) => self.exported(name, p.span.start, top),
                    None => self.unresolve(p.span.start, "a computed key in an exported object"),
                },
                ObjectPropertyKind::SpreadProperty(s) => {
                    self.unresolve(s.span.start, "a spread in an exported object");
                }
            }
        }
    }

    fn module_exports(&mut self, right: &Expression, offset: u32, top: bool) {
        match right {
            Expression::ObjectExpression(object) => self.properties(object, top),
            Expression::CallExpression(call) if is_require(call) => {
                self.unresolve(offset, "`module.exports` re-exports a `require(...)`");
            }
            _ => self.exported("default".into(), offset, top),
        }
    }

    fn text(&self, start: u32, end: u32) -> String {
        collapse(&self.source[start as usize..end as usize])
    }

    fn owner(&self) -> String {
        self.owners
            .last()
            .cloned()
            .unwrap_or_else(|| "(module)".to_string())
    }
}

fn is_require(call: &CallExpression) -> bool {
    matches!(&call.callee, Expression::Identifier(id) if id.name == "require")
}

impl<'a> Visit<'a> for Walk<'_> {
    fn visit_throw_statement(&mut self, it: &ThrowStatement<'a>) {
        self.raises.push(Raise {
            owner: self.owner(),
            line: self.line(it.span.start),
            statement: self.text(it.span.start, it.span.end),
        });
        walk::walk_throw_statement(self, it);
    }

    fn visit_function(&mut self, it: &Function<'a>, flags: ScopeFlags) {
        let name = it
            .id
            .as_ref()
            .map(|i| i.name.to_string())
            .or_else(|| self.pending.take());
        self.pending = None;
        let named = name.is_some();
        self.owners.extend(name);
        walk::walk_function(self, it, flags);
        if named {
            self.owners.pop();
        }
    }

    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        let name = self.pending.take();
        let named = name.is_some();
        self.owners.extend(name);
        walk::walk_arrow_function_expression(self, it);
        if named {
            self.owners.pop();
        }
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        self.pending = None;
        self.classes
            .push(it.id.as_ref().map(|i| i.name.to_string()));
        walk::walk_class(self, it);
        self.classes.pop();
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        let name = static_key(&it.key).unwrap_or_else(|| "(computed)".to_string());
        self.pending = Some(match self.classes.last().cloned().flatten() {
            Some(class) => format!("{class}.{name}"),
            None => name,
        });
        walk::walk_method_definition(self, it);
        self.pending = None;
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        if it.value.as_ref().is_some_and(is_function)
            && let Some(name) = static_key(&it.key)
        {
            self.pending = Some(match self.classes.last().cloned().flatten() {
                Some(class) => format!("{class}.{name}"),
                None => name,
            });
        }
        walk::walk_property_definition(self, it);
        self.pending = None;
    }

    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        if is_function(&it.value)
            && let Some(name) = static_key(&it.key)
        {
            self.pending = Some(name);
        }
        walk::walk_object_property(self, it);
        self.pending = None;
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if is_function_value(it.init.as_ref())
            && let BindingPattern::BindingIdentifier(id) = &it.id
        {
            self.pending = Some(id.name.to_string());
        }
        walk::walk_variable_declarator(self, it);
        self.pending = None;
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        let top = self.top_expressions.contains(&(it.span.start, it.span.end));
        let offset = it.span.start;
        let mut owner_name = None;
        match &it.left {
            AssignmentTarget::StaticMemberExpression(m) if is_module_exports(m) => {
                self.handled.insert(m.span.start);
                self.module_exports(&it.right, offset, top);
            }
            AssignmentTarget::StaticMemberExpression(m) => {
                if let Some(start) = exports_ref(&m.object) {
                    self.handled.insert(start);
                    self.exported(m.property.name.to_string(), offset, top);
                    owner_name = Some(m.property.name.to_string());
                } else {
                    owner_name = Some(self.text(m.span.start, m.span.end));
                }
            }
            AssignmentTarget::ComputedMemberExpression(m) => {
                if let Some(start) = exports_ref(&m.object) {
                    self.handled.insert(start);
                    match &m.expression {
                        Expression::StringLiteral(key) => {
                            self.exported(key.value.display().to_string(), offset, top);
                            owner_name = Some(key.value.display().to_string());
                        }
                        _ => self.unresolve(offset, "a computed key on `exports`"),
                    }
                }
            }
            // Une variable ou un motif: pas une propriété de `exports`. Un `exports` qui y
            // apparaît autrement est relevé par `visit_identifier_reference`.
            _ => {}
        }
        if is_function(&it.right) {
            self.pending = owner_name;
        }
        walk::walk_assignment_expression(self, it);
        self.pending = None;
    }

    fn visit_expression(&mut self, it: &Expression<'a>) {
        if self.depth >= MAX_DEPTH {
            self.too_deep(it.span().start);
            return;
        }
        self.depth += 1;
        walk::walk_expression(self, it);
        self.depth -= 1;
    }

    fn visit_statement(&mut self, it: &Statement<'a>) {
        if self.depth >= MAX_DEPTH {
            self.too_deep(it.span().start);
            return;
        }
        self.depth += 1;
        walk::walk_statement(self, it);
        self.depth -= 1;
    }

    fn visit_ts_type(&mut self, it: &oxc_ast::ast::TSType<'a>) {
        if self.depth >= MAX_DEPTH {
            self.too_deep(it.span().start);
            return;
        }
        self.depth += 1;
        walk::walk_ts_type(self, it);
        self.depth -= 1;
    }

    fn visit_import_expression(&mut self, it: &oxc_ast::ast::ImportExpression<'a>) {
        if !matches!(it.source, Expression::StringLiteral(_)) {
            self.computed_import(it.span.start, &it.source);
        }
        walk::walk_import_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        self.explicit_failure(it);
        // Le premier argument de `require`: une chaîne littérale est suivie par la fermeture,
        // toute autre forme est un site.
        if matches!(&it.callee, Expression::Identifier(id) if id.name == "require") {
            match it.arguments.first().map(Argument::as_expression) {
                Some(Some(Expression::StringLiteral(_))) => {}
                Some(Some(first)) => self.computed_import(it.span.start, first),
                Some(None) => {
                    let line = self.line(it.span.start);
                    self.unreadable.push((
                        line,
                        "a `require` of a spread argument: the module it loads is not known"
                            .to_string(),
                    ));
                }
                // `require()` sans argument lève à l'exécution et ne charge rien.
                None => {}
            }
        }
        if let Expression::StaticMemberExpression(callee) = &it.callee
            && matches!(&callee.object, Expression::Identifier(o) if o.name == "Object")
        {
            let top = self.top_expressions.contains(&(it.span.start, it.span.end));
            let target = it
                .arguments
                .first()
                .and_then(Argument::as_expression)
                .and_then(exports_ref);
            if let Some(start) = target {
                self.handled.insert(start);
                self.object_call(it, callee.property.name.as_str(), top);
            }
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if is_module_exports(it) && !self.handled.contains(&it.span.start) {
            self.unresolve(
                it.span.start,
                "`module.exports` is used in a way the scan cannot follow",
            );
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_identifier_reference(&mut self, it: &IdentifierReference<'a>) {
        if it.name == "exports" && !self.handled.contains(&it.span.start) {
            self.unresolve(
                it.span.start,
                "`exports` is used in a way the scan cannot follow",
            );
        }
        walk::walk_identifier_reference(self, it);
    }
}

impl Walk<'_> {
    /// `Object.defineProperty(exports, 'h', ...)` et `Object.assign(module.exports, { a, b })`.
    fn object_call(&mut self, call: &CallExpression, method: &str, top: bool) {
        let offset = call.span.start;
        match method {
            "defineProperty" => match call.arguments.get(1).and_then(Argument::as_expression) {
                Some(Expression::StringLiteral(key)) => {
                    self.exported(key.value.display().to_string(), offset, top);
                }
                _ => self.unresolve(
                    offset,
                    "`Object.defineProperty` on `exports` with a computed key",
                ),
            },
            "assign" => {
                for argument in call.arguments.iter().skip(1) {
                    match argument.as_expression() {
                        Some(Expression::ObjectExpression(object)) => self.properties(object, top),
                        _ => self.unresolve(offset, "`Object.assign` on `exports` with a value that is not an object literal"),
                    }
                }
            }
            _ => self.unresolve(
                offset,
                "`exports` is passed to an `Object` method the scan cannot follow",
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEPTH: usize = 3000;

    fn survives(source: &str) {
        let facts = read("deep.ts", source);
        assert!(
            !facts.unreadable.is_empty(),
            "the guard should have stopped it"
        );
    }

    #[test]
    fn deep_arrays_do_not_overflow_the_stack() {
        survives(&format!(
            "export const a = {}1{};
",
            "[".repeat(DEPTH),
            "]".repeat(DEPTH)
        ));
    }

    #[test]
    fn deep_parentheses_do_not_overflow_the_stack() {
        survives(&format!(
            "export const a = {}1{};
",
            "(".repeat(DEPTH),
            ")".repeat(DEPTH)
        ));
    }

    #[test]
    fn deep_blocks_around_a_throw_do_not_overflow_the_stack() {
        survives(&format!(
            "export function f() {}throw new Error('x'){}
",
            "{ if (x) ".repeat(DEPTH),
            " }".repeat(DEPTH)
        ));
    }

    #[test]
    fn deep_types_do_not_overflow_the_stack() {
        survives(&format!(
            "export type T = {}number{};
",
            "Array<".repeat(DEPTH),
            ">".repeat(DEPTH)
        ));
    }

    #[test]
    fn a_deep_binding_pattern_does_not_overflow_the_stack() {
        survives(&format!(
            "export const {}x{}: any = y;
",
            "{ a: ".repeat(DEPTH),
            " }".repeat(DEPTH)
        ));
    }

    #[test]
    fn nesting_just_under_the_guard_is_read_without_a_crash() {
        let blocks = format!(
            "export function f() {}throw new Error('x'){}
",
            "{ if (x) ".repeat(120),
            " }".repeat(120)
        );
        let facts = read("deep.ts", &blocks);
        assert!(facts.unreadable.is_empty());
        assert_eq!(facts.raises.len(), 1);
        let arrays = format!(
            "export const a = {}1{};
",
            "[".repeat(250),
            "]".repeat(250)
        );
        assert!(read("deep.ts", &arrays).unreadable.is_empty());
    }

    #[test]
    fn a_file_nested_past_the_guard_is_unreadable_not_parsed() {
        let facts = read(
            "deep.ts",
            &format!(
                "export const a = {}1{};
",
                "[".repeat(1200),
                "]".repeat(1200)
            ),
        );
        assert_eq!(facts.unreadable.len(), 1);
        assert_eq!(facts.unreadable[0].0, 1);
        assert!(facts.named.is_empty());
    }

    #[test]
    fn comparisons_do_not_count_as_nesting() {
        // Deux mille `<` jamais refermés: un fichier ordinaire, lu en entier.
        let source = format!(
            "{}export function last() {{ throw new Error('x'); }}\n",
            "for (let i = 0; i < n; i++) {}\n".repeat(2000)
        );
        let facts = read("loops.ts", &source);
        assert!(facts.unreadable.is_empty(), "{:?}", facts.unreadable);
        assert_eq!(facts.named.len(), 1);
        assert_eq!(facts.raises.len(), 1);
    }
}
