//! L'objet des arguments analysés par yargs (`argv`) quand yargs n'est pas strict: il porte
//! aussi les drapeaux que personne n'a déclarés, donc chaque lecture doit correspondre à une
//! option ou à un positionnel déclaré.
//!
//! On suit l'objet comme `process` dans `leaks`: `yargs(...).argv`, `.parse()`, `.parseSync()`,
//! `.parseAsync()`, les variables qui en portent un, et le premier paramètre des gestionnaires
//! (`.command(..., handler)`, `.middleware(fn)`, `.check(fn)`). Une lecture `argv.x`,
//! `argv["x"]`, `"x" in argv` ou `const { x } = argv` d'un nom non déclaré est un site Flag;
//! toute autre forme (argument d'une fonction, étalement, accès calculé, reste, retour...) en
//! est un aussi, car ce qu'on y lira ne se voit pas. `.strict()` ou `.strictOptions()` posé sur
//! l'analyseur d'où vient l'objet (même chaîne, même variable, ou constructeur de la commande)
//! fait refuser les drapeaux non déclarés: rien n'est alors à signaler pour cet objet.

use std::collections::{HashMap, HashSet};

use oxc_ast::AstKind;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentOperator, AssignmentTarget, BinaryOperator, BindingPattern,
    CallExpression, Expression, LogicalOperator, ObjectPattern, Program, TSTypeAnnotation,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};

use super::cli::{literal_false, root_expr};
use super::syntax::{
    arg_object, arg_text, as_call, as_member, ident, is_function, key_name, method, object_of,
    prop, receiver, text, texts,
};
use super::{Collector, MAX_DEPTH};
use crate::obligations::Family;

const LEAK: &str = "the parsed arguments object is passed on or taken apart while the parser accepts undeclared flags, so the flags read from it cannot be checked";

/// Les clés que yargs met toujours dans l'objet (positionnels, nom du script, après `--`) et
/// les options qu'il ajoute de lui-même.
const YARGS_KEYS: &[&str] = &["_", "$0", "--", "help", "version"];

/// Les méthodes qui rendent l'objet analysé.
const RESULT_METHODS: &[&str] = &["parse", "parseSync", "parseAsync"];

/// Le nom tel que yargs le range: sans tirets ni chevrons, en camelCase (`dry-run` et `dryRun`
/// désignent la même option).
fn canonical(name: &str) -> String {
    let bare = name
        .trim_start_matches('-')
        .trim_start_matches(['<', '['])
        .trim_end_matches([']', '>'])
        .trim_end_matches('.');
    let mut out = String::with_capacity(bare.len());
    let mut upper = false;
    for ch in bare.chars() {
        if ch == '-' && !out.is_empty() {
            upper = true;
        } else if upper {
            out.extend(ch.to_uppercase());
            upper = false;
        } else {
            out.push(ch);
        }
    }
    out
}

/// La fonction reçue par un gestionnaire: `.command(cmd, desc, builder, handler)`,
/// `.command({ handler })`, `.middleware(fn)`, `.check(fn)`.
fn handler<'e, 'a>(call: &'e CallExpression<'a>) -> Option<&'e Expression<'a>> {
    let first = call.arguments.first()?.as_expression()?;
    let found = match method(call).as_deref()? {
        "command" => match object_of(first) {
            Some(object) => prop(object, "handler"),
            None => call.arguments.get(3).and_then(|a| a.as_expression()),
        },
        "middleware" | "check" => Some(first),
        _ => None,
    };
    found.filter(|e| is_function(e))
}

/// Le premier paramètre d'une fonction (sa valeur par défaut retirée).
fn first_param<'e, 'a>(function: &'e Expression<'a>) -> Option<&'e BindingPattern<'a>> {
    let params = match function.get_inner_expression() {
        Expression::ArrowFunctionExpression(f) => &f.params,
        Expression::FunctionExpression(f) => &f.params,
        _ => return None,
    };
    let pattern = &params.items.first()?.pattern;
    Some(match pattern {
        BindingPattern::AssignmentPattern(a) => &a.left,
        other => other,
    })
}

/// L'analyseur d'où vient un objet: l'appel qui l'a créé (`yargs(...)`), le module importé
/// appelé comme singleton (`yargs.argv`), une variable d'origine inconnue (un paramètre), ou
/// une commande (pour un `.strict()` posé dans son constructeur d'options).
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    Factory(u32),
    Singleton,
    Var(String),
    /// La fin de l'appel `.command(...)`: les appels d'une chaîne commencent tous au même
    /// endroit.
    Command(u32),
    /// On ne sait pas: jamais strict.
    Unknown,
}

/// Les origines possibles d'un objet analysé; chacune est un ensemble d'analyseurs dont un
/// seul strict suffit (la commande et son programme). L'objet n'est strict que si chaque
/// origine l'est.
type Origins = Vec<Vec<Key>>;

/// Ce qu'on sait des analyseurs du fichier: l'analyseur de chaque variable, et ceux sur
/// lesquels `.strict()` est posé.
#[derive(Default)]
struct Parsers {
    var_keys: HashMap<String, Key>,
    strict: HashSet<Key>,
}

impl Parsers {
    /// L'analyseur au pied de la chaîne `expr`.
    fn key_of(&self, c: &Collector, expr: &Expression<'_>) -> Key {
        let mut current = expr.get_inner_expression();
        for _ in 0..MAX_DEPTH {
            if let Expression::AwaitExpression(a) = current {
                current = a.argument.get_inner_expression();
                continue;
            }
            if let Some(name) = ident(current) {
                if c.bindings.is_ambiguous(name) {
                    return Key::Unknown;
                }
                if let Some(key) = self.var_keys.get(name) {
                    return key.clone();
                }
                if c.imports.package_for(name) == Some("yargs") {
                    return Key::Singleton;
                }
                return Key::Var(name.to_string());
            }
            if let Some(call) = as_call(current) {
                match receiver(call) {
                    Some(next) if method(call).is_some() => current = next.get_inner_expression(),
                    _ => return Key::Factory(call.span.start),
                }
                continue;
            }
            match as_member(current) {
                Some(member) => current = member.object().get_inner_expression(),
                None => return Key::Unknown,
            }
        }
        Key::Unknown
    }

    /// L'objet refuse-t-il les drapeaux non déclarés, quelle que soit son origine?
    fn is_strict(&self, origins: &Origins) -> bool {
        !origins.is_empty()
            && origins.iter().all(|set| {
                set.iter()
                    .any(|k| *k != Key::Unknown && self.strict.contains(k))
            })
    }

    /// Les origines de l'objet passé à un gestionnaire: la commande et le programme pour
    /// `.command`, le programme pour `.middleware` et `.check`.
    fn handler_origins(&self, c: &Collector, call: &CallExpression<'_>) -> Origins {
        let program = receiver(call).map_or(Key::Unknown, |r| self.key_of(c, r));
        if method(call).as_deref() == Some("command") {
            vec![vec![Key::Command(call.span.end), program]]
        } else {
            vec![vec![program]]
        }
    }

    /// Les origines de l'objet analysé que rend `expr` (`None` si ce n'en est pas un): une
    /// variable qui le porte, `<analyseur>.argv` ou `<analyseur>.parse()` (à travers
    /// parenthèses, assertions de type et `await`).
    fn result(
        &self,
        c: &Collector,
        vars: &HashMap<String, Origins>,
        expr: &Expression<'_>,
    ) -> Option<Origins> {
        let mut inner = expr.get_inner_expression();
        for _ in 0..MAX_DEPTH {
            match inner {
                Expression::AwaitExpression(a) => inner = a.argument.get_inner_expression(),
                _ => break,
            }
        }
        if let Some(name) = ident(inner) {
            return vars.get(name).cloned();
        }
        match inner {
            Expression::StaticMemberExpression(m)
                if m.property.name.as_str() == "argv" && c.parser_root(&m.object, 0) =>
            {
                Some(vec![vec![self.key_of(c, &m.object)]])
            }
            Expression::CallExpression(call) if is_result_call(c, call) => {
                let r = receiver(call)?;
                Some(vec![vec![self.key_of(c, r)]])
            }
            _ => None,
        }
    }
}

/// Lit les sites de l'objet analysé de yargs.
pub(super) fn find(collector: &mut Collector, program: &Program<'_>) {
    if !collector.yargs_active() {
        return;
    }
    let mut pre = Prepass {
        c: collector,
        parsers: Parsers::default(),
        vars: HashMap::new(),
        aliases: Vec::new(),
    };
    // Un alias d'un alias peut être déclaré avant celui-ci: on relit jusqu'à ce que rien ne
    // change.
    for _ in 0..4 {
        let before = pre.size();
        pre.aliases.clear();
        pre.visit_program(program);
        if pre.size() == before {
            break;
        }
    }
    let (vars, aliases, parsers) = (pre.vars, pre.aliases, pre.parsers);
    let declared = declared(collector, &aliases);
    let mut finder = Finder {
        c: collector,
        vars,
        parsers,
        declared,
        handlers: HashMap::new(),
        scopes: Vec::new(),
        parents: Vec::new(),
    };
    finder.visit_program(program);
}

/// Les noms déclarés (options, alias, positionnels), sous leur forme canonique.
fn declared(c: &Collector, aliases: &[Vec<String>]) -> HashSet<String> {
    let mut names: HashSet<String> = YARGS_KEYS.iter().map(|k| (*k).to_string()).collect();
    for found in c.out.found.iter().filter(|f| f.family == Family::Flag) {
        names.insert(canonical(&found.name));
        let detail = found.detail.as_deref().unwrap_or_default();
        for token in detail.split(' ').filter(|t| t.starts_with('-')) {
            names.insert(canonical(token));
        }
    }
    // `.alias("p", "port")`: un groupe dont un nom est déclaré l'est en entier.
    for group in aliases {
        if group.iter().any(|n| names.contains(&canonical(n))) {
            names.extend(group.iter().map(|n| canonical(n)));
        }
    }
    names
}

/// Avant la visite: les variables qui portent l'objet, les alias, les analyseurs stricts.
struct Prepass<'c> {
    c: &'c Collector,
    parsers: Parsers,
    vars: HashMap<String, Origins>,
    aliases: Vec<Vec<String>>,
}

/// Cherche `.strict()` posé sur le paramètre `param` d'un constructeur d'options.
struct StrictScan<'p> {
    param: &'p str,
    found: bool,
}

impl<'a> Visit<'a> for StrictScan<'_> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if is_strict_call(it)
            && receiver(it).is_some_and(|r| ident(root_expr(r)) == Some(self.param))
        {
            self.found = true;
        }
        walk::walk_call_expression(self, it);
    }
}

/// `.strict()` ou `.strictOptions()`, sans `false`.
fn is_strict_call(call: &CallExpression<'_>) -> bool {
    matches!(method(call).as_deref(), Some("strict" | "strictOptions")) && !literal_false(call)
}

impl Prepass<'_> {
    fn size(&self) -> usize {
        self.vars.values().map(Vec::len).sum::<usize>()
            + self.parsers.var_keys.len()
            + self.parsers.strict.len()
    }

    fn bind(&mut self, pattern: &BindingPattern<'_>, origins: Origins) {
        if let BindingPattern::BindingIdentifier(id) = pattern {
            self.bind_name(id.name.as_str(), origins);
        }
    }

    fn bind_name(&mut self, name: &str, origins: Origins) {
        let known = self.vars.entry(name.to_string()).or_default();
        for set in origins {
            if !known.contains(&set) {
                known.push(set);
            }
        }
    }

    /// `.command(nom, desc, (y) => y.strict(), ...)`: la commande est stricte.
    fn strict_builder(&mut self, call: &CallExpression<'_>) {
        if method(call).as_deref() != Some("command") {
            return;
        }
        let first = call.arguments.first().and_then(|a| a.as_expression());
        let builder = match first.and_then(object_of) {
            Some(object) => prop(object, "builder"),
            None => call.arguments.get(2).and_then(|a| a.as_expression()),
        };
        let Some(builder) = builder.filter(|b| is_function(b)) else {
            return;
        };
        let Some(BindingPattern::BindingIdentifier(param)) = first_param(builder) else {
            return;
        };
        let mut scan = StrictScan {
            param: param.name.as_str(),
            found: false,
        };
        scan.visit_expression(builder);
        if scan.found {
            self.parsers.strict.insert(Key::Command(call.span.end));
        }
    }

    fn alias_call(&mut self, call: &CallExpression<'_>) {
        let Some(first) = call.arguments.first() else {
            return;
        };
        if let Some(object) = arg_object(first) {
            for property in &object.properties {
                if let oxc_ast::ast::ObjectPropertyKind::ObjectProperty(p) = property
                    && let (Some(key), Some(values)) = (key_name(&p.key), texts(&p.value))
                {
                    self.aliases
                        .push(std::iter::once(key).chain(values).collect());
                }
            }
            return;
        }
        let second = call.arguments.get(1).and_then(|a| a.as_expression());
        if let (Some(key), Some(values)) = (arg_text(first), second.and_then(texts)) {
            self.aliases
                .push(std::iter::once(key).chain(values).collect());
        }
    }
}

fn is_result_call(c: &Collector, call: &CallExpression<'_>) -> bool {
    method(call).is_some_and(|m| RESULT_METHODS.contains(&m.as_str()))
        && receiver(call).is_some_and(|r| c.parser_root(r, 0))
}

impl<'a> Visit<'a> for Prepass<'_> {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        // Sur l'analyseur seulement: `.strict()` de zod n'est pas celui de yargs. Un `.strict()`
        // dont l'analyseur est inconnu ne rend rien strict.
        if is_strict_call(it)
            && let Some(r) = receiver(it).filter(|r| self.c.parser_root(r, 0))
        {
            let key = self.parsers.key_of(self.c, r);
            if key != Key::Unknown {
                self.parsers.strict.insert(key);
            }
        }
        if method(it).as_deref() == Some("alias") {
            self.alias_call(it);
        }
        self.strict_builder(it);
        if let Some(param) = handler(it).and_then(first_param) {
            let origins = self.parsers.handler_origins(self.c, it);
            self.bind(param, origins);
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(id), Some(init)) = (&it.id, &it.init)
            && self.c.parser_root(init, 0)
        {
            let key = self.parsers.key_of(self.c, init);
            self.parsers
                .var_keys
                .insert(id.name.as_str().to_string(), key);
        }
        let origins = it
            .init
            .as_ref()
            .and_then(|e| self.parsers.result(self.c, &self.vars, e));
        if let Some(origins) = origins {
            self.bind(&it.id, origins);
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if let (AssignmentOperator::Assign, AssignmentTarget::AssignmentTargetIdentifier(id)) =
            (it.operator, &it.left)
            && let Some(origins) = self.parsers.result(self.c, &self.vars, &it.right)
        {
            self.bind_name(id.name.as_str(), origins);
        }
        walk::walk_assignment_expression(self, it);
    }
}

struct Finder<'a, 'c> {
    c: &'c mut Collector,
    vars: HashMap<String, Origins>,
    parsers: Parsers,
    declared: HashSet<String>,
    /// Les gestionnaires vus dans un appel, pas encore ouverts: début de la fonction → nom de
    /// son paramètre et origines de l'objet qu'il reçoit.
    handlers: HashMap<u32, (String, Origins)>,
    /// Les gestionnaires ouverts: leur paramètre désigne l'objet de leur commande, plus
    /// précisément que l'union de tous les paramètres du même nom.
    scopes: Vec<(u32, String, Origins)>,
    /// Les nœuds ouverts, du programme au parent du nœud courant.
    parents: Vec<AstKind<'a>>,
}

impl<'a> Visit<'a> for Finder<'a, '_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        self.check(kind);
        self.parents.push(kind);
    }

    fn leave_node(&mut self, kind: AstKind<'a>) {
        self.parents.pop();
        let function = matches!(
            kind,
            AstKind::ArrowFunctionExpression(_) | AstKind::Function(_)
        );
        if function && self.scopes.last().is_some_and(|s| s.0 == kind.span().start) {
            self.scopes.pop();
        }
    }

    fn visit_ts_type_annotation(&mut self, _it: &TSTypeAnnotation<'a>) {}
}

impl<'a> Finder<'a, '_> {
    /// Les origines de l'objet qu'un nom porte: le paramètre du gestionnaire ouvert le plus
    /// proche, sinon toutes les liaisons du nom.
    fn origins_of(&self, name: &str) -> Option<&Origins> {
        self.scopes
            .iter()
            .rev()
            .find(|s| s.1 == name)
            .map(|s| &s.2)
            .or_else(|| self.vars.get(name))
    }

    fn check(&mut self, kind: AstKind<'a>) {
        match kind {
            AstKind::ArrowFunctionExpression(_) | AstKind::Function(_) => {
                let start = kind.span().start;
                if let Some((name, origins)) = self.handlers.remove(&start) {
                    self.scopes.push((start, name, origins));
                }
            }
            AstKind::IdentifierReference(id) => {
                let strict = match self.origins_of(id.name.as_str()) {
                    Some(origins) => self.parsers.is_strict(origins),
                    None => true,
                };
                if !strict {
                    self.result_use(id.span);
                }
            }
            AstKind::StaticMemberExpression(m)
                if m.property.name.as_str() == "argv" && self.c.parser_root(&m.object, 0) =>
            {
                let origins = vec![vec![self.parsers.key_of(self.c, &m.object)]];
                if !self.parsers.is_strict(&origins) {
                    self.result_use(m.span);
                }
            }
            AstKind::CallExpression(call) => {
                if let Some(r) = receiver(call).filter(|_| is_result_call(self.c, call)) {
                    let origins = vec![vec![self.parsers.key_of(self.c, r)]];
                    if !self.parsers.is_strict(&origins) {
                        self.result_use(call.span);
                    }
                }
                let Some(function) = handler(call) else {
                    return;
                };
                let origins = self.parsers.handler_origins(self.c, call);
                let strict = self.parsers.is_strict(&origins);
                let param = first_param(function);
                match param {
                    Some(BindingPattern::ObjectPattern(object)) if !strict => {
                        self.pattern(object);
                    }
                    Some(BindingPattern::BindingIdentifier(id)) => {
                        let start = function.get_inner_expression().span().start;
                        self.handlers
                            .insert(start, (id.name.as_str().to_string(), origins));
                    }
                    // Sans paramètre, le gestionnaire ne reçoit pas l'objet; strict, tout nom
                    // qu'il lit est déclaré.
                    None => {}
                    Some(_) if strict => {}
                    // `([a]) =>`: une forme qu'on ne lit pas.
                    Some(other) => self.leak(other.span()),
                }
            }
            _ => {}
        }
    }

    /// Une lecture du nom `name` sur l'objet analysé.
    fn read(&mut self, name: &str, span: Span) {
        if !self.declared.contains(&canonical(name)) {
            let reason = format!("argv.{name} is read but not declared");
            self.c.unresolved(Family::Flag, span, &reason);
        }
    }

    fn leak(&mut self, span: Span) {
        self.c.unresolved(Family::Flag, span, LEAK);
    }

    /// `const { a, b: c, ...rest } = argv`.
    fn pattern(&mut self, object: &ObjectPattern<'_>) {
        for property in &object.properties {
            match key_name(&property.key) {
                Some(name) if !property.computed => self.read(&name, property.span),
                _ => self.leak(property.span),
            }
        }
        if let Some(rest) = &object.rest {
            self.leak(rest.span);
        }
    }

    /// L'objet est à `span`: on remonte jusqu'au parent qui décide de ce qu'on en fait.
    fn result_use(&mut self, span: Span) {
        let mut child = span;
        let parents: Vec<AstKind<'a>> =
            self.parents.iter().rev().take(MAX_DEPTH).copied().collect();
        for parent in parents {
            match parent {
                AstKind::ParenthesizedExpression(_)
                | AstKind::TSAsExpression(_)
                | AstKind::TSSatisfiesExpression(_)
                | AstKind::TSNonNullExpression(_)
                | AstKind::TSTypeAssertion(_)
                | AstKind::ChainExpression(_)
                | AstKind::AwaitExpression(_) => child = parent.span(),
                AstKind::StaticMemberExpression(m) => {
                    if m.object.span() == child {
                        self.read(m.property.name.as_str(), m.span);
                    }
                    return;
                }
                AstKind::ComputedMemberExpression(m) => {
                    let key = m.static_property_name();
                    match key.as_ref().and_then(|k| k.as_str()) {
                        Some(name) if m.object.span() == child => self.read(name, m.span),
                        _ => self.leak(m.span),
                    }
                    return;
                }
                AstKind::VariableDeclarator(d) => {
                    if d.init.as_ref().is_some_and(|e| e.span() == child) {
                        match &d.id {
                            BindingPattern::BindingIdentifier(_) => {}
                            BindingPattern::ObjectPattern(object) => self.pattern(object),
                            other => self.leak(other.span()),
                        }
                    }
                    return;
                }
                AstKind::AssignmentExpression(a) => {
                    let alias = matches!(a.left, AssignmentTarget::AssignmentTargetIdentifier(_));
                    if a.right.span() == child && !alias {
                        self.leak(a.span);
                    }
                    return;
                }
                AstKind::BinaryExpression(b) => {
                    if b.operator == BinaryOperator::In && b.right.span() == child {
                        match text(&b.left) {
                            Some(name) => self.read(&name, b.span),
                            None => self.leak(b.span),
                        }
                    }
                    return;
                }
                AstKind::CallExpression(call) => {
                    if call.callee.span() != child {
                        self.leak(call.span);
                    }
                    return;
                }
                AstKind::UnaryExpression(_)
                | AstKind::IfStatement(_)
                | AstKind::WhileStatement(_)
                | AstKind::DoWhileStatement(_)
                | AstKind::ExpressionStatement(_) => return,
                AstKind::LogicalExpression(l) => {
                    if !(l.operator == LogicalOperator::And && l.left.span() == child) {
                        self.leak(l.span);
                    }
                    return;
                }
                AstKind::ConditionalExpression(c) => {
                    if c.test.span() != child {
                        self.leak(c.span);
                    }
                    return;
                }
                AstKind::SequenceExpression(s) => {
                    if s.expressions.last().is_some_and(|e| e.span() == child) {
                        self.leak(s.span);
                    }
                    return;
                }
                other => {
                    self.leak(other.span());
                    return;
                }
            }
        }
    }
}
