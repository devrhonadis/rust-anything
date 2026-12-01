//! Les exports et les chemins d'erreur, liés aux cas des crates d'unité.
//!
//! Le lien passe par le manifeste de la crate, pas par le champ `module` d'un cas (que
//! l'enregistrement ne garde pas): une crate désigne l'export `nom` du fichier `fichier`, et ses
//! cas `{"fn": "nom"}` l'appellent. `bridge` refuse qu'un nom soit défini deux fois dans une unité,
//! donc dans une crate un nom désigne un seul fichier.
//!
//! Un chemin d'erreur n'est lié que par `error-message`: l'instruction doit être de la forme « une
//! erreur construite avec un littéral simple pour tout argument » (`throw new T('msg')`,
//! `throw T('msg')`, `raise T("msg")`), et l'échec enregistré doit porter exactement ce message
//! (égalité, jamais inclusion), avec le même type quand le cas le note (`{"name","message"}` ou
//! `"Type: message"`). Un message calculé, un gabarit, un échappement, un deuxième argument ou une
//! instruction tronquée ne se lisent pas: le chemin reste sans cas. Il n'y a pas de règle « le seul
//! chemin du propriétaire »: un chemin sans message lisible ne se lie jamais seul.

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use crate::bridge::Manifest;
use crate::lang::Lang;
use crate::obligations::{Family, Ledger, Obligation, export_id};
use crate::ts::exports::{ExportedClass, ExportedFn};

use super::sources::{UnitCase, UnitCrate};
use super::{Verdict, cite, file_of};

/// Longueur maximale, en caractères, de l'instruction citée dans un candidat.
const CANDIDATE_STATEMENT: usize = 80;

/// Ce que l'on lit d'une instruction qui lève.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Thrown {
    /// Une erreur de ce type, construite avec ce littéral pour seul argument.
    Simple { ty: String, message: String },
    /// Une forme que la règle ne lit pas, avec pourquoi.
    Unreadable(&'static str),
}

/// Lit `throw new T('msg')`, `throw T('msg')` ou `raise T("msg")`, un `;` final permis. Tout le
/// reste est illisible: un échappement, un gabarit, une f-string, un guillemet non fermé, une
/// concaténation, un autre argument (Python en ferait `str(e)` d'un tuple), un `from`.
pub(super) fn thrown(statement: &str) -> Thrown {
    let s = statement.trim();
    let Some(rest) = s.strip_prefix("throw").or_else(|| s.strip_prefix("raise")) else {
        return Thrown::Unreadable("not a throw or raise statement");
    };
    if !rest.starts_with(char::is_whitespace) {
        return Thrown::Unreadable("not a throw or raise statement");
    }
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix("new")
        .filter(|r| r.starts_with(char::is_whitespace))
        .map_or(rest, str::trim_start);
    let end = rest
        .find(|c: char| !(c.is_alphanumeric() || matches!(c, '_' | '.' | '$')))
        .unwrap_or(rest.len());
    let ty = &rest[..end];
    let Some(args) = rest[end..].trim_start().strip_prefix('(') else {
        return Thrown::Unreadable("not an error built with a message literal");
    };
    if ty.is_empty() {
        return Thrown::Unreadable("not an error built with a message literal");
    }
    let args = args.trim_start();
    let quote = match args.chars().next() {
        Some(q @ ('\'' | '"')) => q,
        Some('`') => return Thrown::Unreadable("a template literal"),
        _ => return Thrown::Unreadable("a message that is not a plain string literal"),
    };
    if args.starts_with(&quote.to_string().repeat(3)) {
        return Thrown::Unreadable("a triple-quoted string");
    }
    let body = &args[1..];
    let Some(close) = body.find(quote) else {
        return Thrown::Unreadable("an unterminated string");
    };
    let message = &body[..close];
    if message.contains('\\') {
        return Thrown::Unreadable("a string with an escape");
    }
    if message.is_empty() {
        return Thrown::Unreadable("an empty message");
    }
    let tail = body[close + 1..].trim();
    let tail = tail.strip_suffix(';').map_or(tail, str::trim_end);
    if tail != ")" {
        return Thrown::Unreadable("more than a single message literal in the call");
    }
    Thrown::Simple {
        ty: ty.to_string(),
        message: message.to_string(),
    }
}

/// Le dernier composant d'un type (`errors.Bad` donne `Bad`): le nom que les cas enregistrent.
fn simple_name(ty: &str) -> &str {
    ty.rsplit('.').next().unwrap_or(ty)
}

/// Une erreur de l'original: la référence du cas qui l'a vue, son type quand le cas le note, et son
/// message.
struct Failure {
    reference: String,
    ty: Option<String>,
    message: String,
}

/// Ce que les cas d'un propriétaire ont enregistré comme échecs.
#[derive(Default)]
struct Seen {
    failures: Vec<Failure>,
    /// Les cas qui ont échoué sans qu'on lise le message (une panique, une forme inconnue).
    opaque: BTreeSet<String>,
}

/// Ce qu'un cas, ou le résultat d'un appel, a enregistré.
enum Outcome {
    Passed,
    Failed {
        ty: Option<String>,
        message: String,
    },
    /// Il a échoué, mais le texte ne se lit pas.
    Opaque,
}

/// L'issue enregistrée. En Python, `error` est `"Type: message"`; en TypeScript, le message seul
/// ou `{"name","message"}`; ailleurs, le message et `error_type`.
fn outcome(value: &Value, python: bool) -> Outcome {
    if value.get("panic").is_some() {
        return Outcome::Opaque;
    }
    let Some(error) = value.get("error") else {
        return Outcome::Passed;
    };
    match error {
        Value::String(text) if python => match text.split_once(": ") {
            Some((ty, message)) if !ty.is_empty() && !ty.contains(char::is_whitespace) => {
                Outcome::Failed {
                    ty: Some(ty.to_string()),
                    message: message.to_string(),
                }
            }
            _ => Outcome::Opaque,
        },
        Value::String(text) => Outcome::Failed {
            ty: value
                .get("error_type")
                .and_then(Value::as_str)
                .map(str::to_string),
            message: text.clone(),
        },
        Value::Object(map) => match map.get("message").and_then(Value::as_str) {
            Some(message) => Outcome::Failed {
                ty: ["name", "type"]
                    .iter()
                    .find_map(|k| map.get(*k).and_then(Value::as_str))
                    .map(str::to_string),
                message: message.to_string(),
            },
            None => Outcome::Opaque,
        },
        _ => Outcome::Opaque,
    }
}

struct Sibling {
    id: String,
    thrown: Thrown,
    statement: String,
}

pub(super) struct Index<'a> {
    crates: &'a [UnitCrate],
    /// Les chemins d'erreur du registre par (fichier, propriétaire).
    siblings: BTreeMap<(String, String), Vec<Sibling>>,
    /// Les cas Python enregistrent l'erreur sous la forme `Type: message`.
    python: bool,
}

impl<'a> Index<'a> {
    pub fn new(crates: &'a [UnitCrate], ledger: &Ledger) -> Self {
        let mut siblings: BTreeMap<(String, String), Vec<Sibling>> = BTreeMap::new();
        for o in ledger
            .obligations
            .iter()
            .filter(|o| o.family == Family::ErrorPath)
        {
            let statement = o.detail.clone().unwrap_or_default();
            siblings
                .entry((file_of(o), o.name.clone()))
                .or_default()
                .push(Sibling {
                    id: o.id.clone(),
                    thrown: thrown(&statement),
                    statement,
                });
        }
        Self {
            crates,
            siblings,
            python: ledger.language == Lang::Python,
        }
    }

    /// Les crates dont l'unité couvre le fichier.
    fn covering<'s>(
        &'s self,
        file: &'s str,
        unit: Option<&'s str>,
    ) -> impl Iterator<Item = &'a UnitCrate> + 's {
        self.crates
            .iter()
            .filter(move |c| covers(&c.manifest.unit, file, unit))
    }

    pub fn export(&self, o: &Obligation) -> Verdict {
        let file = file_of(o);
        let (head, member) = match o.name.split_once('.') {
            Some((class, method)) => (class, Some(method)),
            None => (o.name.as_str(), None),
        };
        let covering: Vec<&UnitCrate> = self.covering(&file, o.unit.as_deref()).collect();
        let candidate_of = |params: Option<&ExportedFn>| fn_candidate(&o.name, params);

        for c in &covering {
            for j in &c.manifest.js_only {
                if same_file(&j.file, &file)
                    && (j.name == o.name || (member.is_some() && j.name == head))
                {
                    return Verdict::uncovered(
                        format!("kept in the original, not bridged: {}", j.reason),
                        Some(candidate_of(None)),
                    );
                }
            }
        }

        // Une fonction exportée sous ce nom exact.
        let mut bridged: Vec<(&UnitCrate, &ExportedFn)> = Vec::new();
        for c in &covering {
            for f in &c.manifest.exports {
                if same_file(&f.file, &file) && f.name == o.name {
                    bridged.push((c, f));
                }
            }
        }
        if let Some(&(_, first)) = bridged.first() {
            let mut cases = BTreeSet::new();
            for (c, _) in &bridged {
                for line in fn_case_lines(&c.cases, &o.name) {
                    cases.insert(c.reference(line));
                }
            }
            return if cases.is_empty() {
                Verdict::uncovered(
                    format!(
                        "bridged in {}, but no recorded case calls `{}`",
                        folders(&bridged),
                        o.name
                    ),
                    Some(candidate_of(Some(first))),
                )
            } else {
                Verdict::matched("unit-fn", cases)
            };
        }

        let Some(method) = member else {
            return self.class(o, &covering, &file);
        };
        if method == "constructor" {
            return Verdict::uncovered(
                "a constructor is not linked automatically: bind a case",
                Some(class_candidate(head, "<method>")),
            );
        }
        let classes = classes_of(&covering, &file, head);
        let Some((_, class)) = classes.first() else {
            return self.nowhere(o);
        };
        let Some(entry) = class
            .methods
            .iter()
            .find(|m| m.name == method || m.name == o.name)
        else {
            return Verdict::uncovered(
                "not a method the bridge lists (a getter, a setter, a field or an accessor): \
                 bind a case",
                Some(class_candidate(head, method)),
            );
        };
        let entry_name = entry.name.as_str();
        let mut cases = BTreeSet::new();
        let mut unaligned = BTreeSet::new();
        for (c, _) in &classes {
            let (lined_up, off) = method_case_lines(&c.cases, head, method, entry_name);
            cases.extend(lined_up.into_iter().map(|line| c.reference(line)));
            unaligned.extend(off.into_iter().map(|line| c.reference(line)));
        }
        if !cases.is_empty() {
            return Verdict::matched("unit-method", cases);
        }
        let note = if unaligned.is_empty() {
            format!("no recorded case calls `{}`", o.name)
        } else {
            format!(
                "{} call it, but their recorded results do not line up with the calls (the \
                 constructor failed?)",
                cite(&unaligned)
            )
        };
        Verdict::uncovered(note, Some(class_candidate(head, method)))
    }

    /// Un nom sans point qui n'est pas une fonction: une classe.
    fn class(&self, o: &Obligation, covering: &[&UnitCrate], file: &str) -> Verdict {
        let classes = classes_of(covering, file, &o.name);
        if classes.is_empty() {
            return self.nowhere(o);
        }
        let mut cases = BTreeSet::new();
        for (c, _) in &classes {
            for line in class_case_lines(&c.cases, &o.name) {
                cases.insert(c.reference(line));
            }
        }
        if cases.is_empty() {
            Verdict::uncovered(
                format!("no recorded case constructs `{}`", o.name),
                Some(class_candidate(&o.name, "<method>")),
            )
        } else {
            Verdict::matched("unit-class", cases)
        }
    }

    /// L'export n'appartient à aucune crate.
    fn nowhere(&self, o: &Obligation) -> Verdict {
        let note = if self.crates.is_empty() {
            "no unit crate under rust/ lists it: bridge the unit and record its cases".to_string()
        } else {
            "not an export of any bridged unit: bridge it, or bind a case".to_string()
        };
        Verdict::uncovered(note, Some(fn_candidate(&o.name, None)))
    }

    pub fn error(&self, o: &Obligation) -> Verdict {
        let file = file_of(o);
        let owner = o.name.as_str();
        let statement = o.detail.as_deref().unwrap_or_default();
        let candidate = (owner != "(module)").then(|| error_candidate(owner, statement));
        let uncovered = |note: String| Verdict::uncovered(note, candidate.clone());
        if owner == "(module)" {
            return uncovered(
                "raised at module level, outside any function: bind a case".to_string(),
            );
        }
        let (ty, literal) = match thrown(statement) {
            Thrown::Simple { ty, message } => (ty, message),
            Thrown::Unreadable(why) => {
                return uncovered(format!("the message is {why}: bind a case"));
            }
        };
        let want = simple_name(&ty);
        let own = self
            .siblings
            .get(&(file.clone(), owner.to_string()))
            .map_or(&[][..], Vec::as_slice);
        let seen = match self.failures(o, &file, owner) {
            Ok(f) => f,
            Err(note) => return uncovered(note),
        };
        let mut cases = BTreeSet::new();
        let mut ambiguous = BTreeSet::new();
        for failure in &seen.failures {
            if failure.message != literal || failure.ty.as_deref().is_some_and(|t| t != want) {
                continue;
            }
            let rival = own
                .iter()
                .any(|s| s.id != o.id && competes(s, failure, &literal, want));
            if rival {
                ambiguous.insert(failure.reference.clone());
            } else {
                cases.insert(failure.reference.clone());
            }
        }
        if !cases.is_empty() {
            return Verdict::matched("error-message", cases);
        }
        let note = if !ambiguous.is_empty() {
            format!(
                "{} fail with the same message as another error path of `{owner}` (same type, or \
                 a type the case does not record): bind a case",
                cite(&ambiguous)
            )
        } else if seen.failures.is_empty() && seen.opaque.is_empty() {
            format!("no recorded case of `{owner}` fails")
        } else if seen.failures.is_empty() {
            format!(
                "the failures recorded for `{owner}` have a text the rule cannot read ({}): bind \
                 a case",
                cite(&seen.opaque)
            )
        } else {
            format!(
                "no recorded failure of `{owner}` has exactly this message (`{literal}`) and this \
                 type (`{want}`)"
            )
        };
        uncovered(note)
    }

    /// Les échecs enregistrés du propriétaire, ou pourquoi on ne peut pas les lire.
    fn failures(&self, o: &Obligation, file: &str, owner: &str) -> Result<Seen, String> {
        let covering: Vec<&UnitCrate> = self.covering(file, o.unit.as_deref()).collect();
        let mut out = Seen::default();
        if let Some((class, method)) = owner.split_once('.') {
            let classes = classes_of(&covering, file, class);
            let listed = classes.iter().any(|(_, k)| {
                k.methods
                    .iter()
                    .any(|m| m.name == method || m.name == owner)
            });
            if !listed {
                return Err(format!(
                    "`{owner}` is not a method of a class bridged from this file: bind a case"
                ));
            }
            for (c, _) in &classes {
                for case in &c.cases {
                    let at = (*c, case.line, &case.value);
                    class_failures(at, (class, method, owner), self.python, &mut out);
                }
            }
            return Ok(out);
        }
        let bridged = covering.iter().any(|c| {
            c.manifest
                .exports
                .iter()
                .any(|f| same_file(&f.file, file) && f.name == owner)
        });
        if !bridged {
            return Err(format!(
                "`{owner}` is not an exported function of a bridged unit: bind a case"
            ));
        }
        for c in &covering {
            for case in &c.cases {
                if is_call(&case.value, "fn", owner) {
                    record(&mut out, c.reference(case.line), &case.value, self.python);
                }
            }
        }
        Ok(out)
    }
}

/// Note l'échec d'un cas ou d'un appel dans `seen`, s'il y en a un.
fn record(seen: &mut Seen, reference: String, value: &Value, python: bool) {
    match outcome(value, python) {
        Outcome::Passed => {}
        Outcome::Failed { ty, message } => seen.failures.push(Failure {
            reference,
            ty,
            message,
        }),
        Outcome::Opaque => {
            seen.opaque.insert(reference);
        }
    }
}

/// Un autre chemin du même propriétaire pourrait-il avoir produit cet échec?
fn competes(rival: &Sibling, failure: &Failure, literal: &str, want: &str) -> bool {
    match &rival.thrown {
        Thrown::Simple { ty, message } => {
            message == literal && (failure.ty.is_none() || simple_name(ty) == want)
        }
        // Un message que l'on ne lit pas peut être n'importe lequel: il rivalise quand son texte
        // écrit contient ce que cette instruction écrit.
        Thrown::Unreadable(_) => rival.statement.contains(literal),
    }
}

/// Les échecs de la méthode `method` de `class` dans un cas de classe: `at` est la crate, la ligne
/// et le cas; `names` la classe, la méthode et son nom complet.
fn class_failures(
    at: (&UnitCrate, usize, &Value),
    names: (&str, &str, &str),
    python: bool,
    out: &mut Seen,
) {
    let (c, line, value) = at;
    let (class, method, full) = names;
    if !is_call(value, "class", class) || !aligned(value) {
        return;
    }
    let (Some(calls), Some(results)) = (value["calls"].as_array(), value["results"].as_array())
    else {
        return;
    };
    for (k, result) in results.iter().enumerate().skip(1) {
        let named = calls
            .get(k - 1)
            .and_then(|call| call["method"].as_str())
            .is_some_and(|m| m == method || m == full);
        if named {
            record(out, c.reference(line), result, python);
        }
    }
}

/// Les lignes des cas qui appellent la fonction `name`: la règle `unit-fn`, sans registre, pour que
/// `gate` et les preuves décident « a un cas » par le même code.
pub(crate) fn fn_case_lines(cases: &[UnitCase], name: &str) -> Vec<usize> {
    cases
        .iter()
        .filter(|c| is_call(&c.value, "fn", name))
        .map(|c| c.line)
        .collect()
}

/// Les lignes des cas qui construisent la classe `name`: la règle `unit-class`.
pub(crate) fn class_case_lines(cases: &[UnitCase], name: &str) -> Vec<usize> {
    cases
        .iter()
        .filter(|c| is_call(&c.value, "class", name))
        .map(|c| c.line)
        .collect()
}

/// Les lignes des cas de `class` qui appellent `method` (ou `entry_name`, son nom complet), avec
/// des résultats alignés sur les appels, puis celles qui l'appellent sans qu'on sache lequel est
/// lequel: la règle `unit-method`.
pub(crate) fn method_case_lines(
    cases: &[UnitCase],
    class: &str,
    method: &str,
    entry_name: &str,
) -> (Vec<usize>, Vec<usize>) {
    let mut lined_up = Vec::new();
    let mut off = Vec::new();
    for case in cases {
        if !is_call(&case.value, "class", class) || !calls(&case.value, method, entry_name) {
            continue;
        }
        if aligned(&case.value) {
            lined_up.push(case.line);
        } else {
            off.push(case.line);
        }
    }
    (lined_up, off)
}

/// Un export du manifeste qu'aucun cas enregistré n'exerce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Uncased {
    /// L'identifiant de l'obligation (`export:<fichier>#<nom>`).
    pub id: String,
    /// Le nom de l'export, `Classe.méthode` pour une méthode.
    pub name: String,
}

/// Les exports de la crate (fonctions, classes et méthodes que le manifeste liste, hors
/// `js_only`) sans cas dans `cases`, jugés par les mêmes règles que les preuves.
pub(crate) fn exports_without_case(manifest: &Manifest, cases: &[UnitCase]) -> Vec<Uncased> {
    let mut out = Vec::new();
    let mut push = |file: &str, name: &str| {
        out.push(Uncased {
            id: export_id(&file.replace('\\', "/"), name),
            name: name.to_string(),
        });
    };
    for f in &manifest.exports {
        if fn_case_lines(cases, &f.name).is_empty() {
            push(&f.file, &f.name);
        }
    }
    for class in &manifest.classes {
        if class_case_lines(cases, &class.name).is_empty() {
            push(&class.file, &class.name);
        }
        for m in &class.methods {
            let method = m
                .name
                .strip_prefix(&format!("{}.", class.name))
                .unwrap_or(&m.name);
            if method_case_lines(cases, &class.name, method, &m.name)
                .0
                .is_empty()
            {
                push(&class.file, &format!("{}.{method}", class.name));
            }
        }
    }
    out
}

/// Le cas `key` (`fn` ou `class`) désigne `name` et a un résultat enregistré.
fn is_call(value: &Value, key: &str, name: &str) -> bool {
    if value.get(key).and_then(Value::as_str) != Some(name) {
        return false;
    }
    if key == "fn" {
        return ["ok", "error", "panic"]
            .iter()
            .any(|k| value.get(k).is_some());
    }
    value["results"].as_array().is_some_and(|r| !r.is_empty())
}

/// Le cas de classe appelle la méthode `method` (ou `full`, son nom complet).
fn calls(value: &Value, method: &str, full: &str) -> bool {
    value["calls"].as_array().is_some_and(|calls| {
        calls.iter().any(|c| {
            c["method"]
                .as_str()
                .is_some_and(|m| m == method || m == full)
        })
    })
}

/// Les résultats suivent les appels: celui du constructeur, puis un par appel. Sinon (le
/// constructeur a échoué, les appels n'ont pas eu lieu) on ne sait pas lequel est lequel.
fn aligned(value: &Value) -> bool {
    match (value["calls"].as_array(), value["results"].as_array()) {
        (Some(calls), Some(results)) => results.len() == calls.len() + 1,
        _ => false,
    }
}

/// Les classes du fichier que les crates listent sous ce nom.
fn classes_of<'a>(
    covering: &[&'a UnitCrate],
    file: &str,
    name: &str,
) -> Vec<(&'a UnitCrate, &'a ExportedClass)> {
    covering
        .iter()
        .flat_map(|c| {
            c.manifest
                .classes
                .iter()
                .filter(move |k| same_file(&k.file, file) && k.name == name)
                .map(move |k| (*c, k))
        })
        .collect()
}

fn folders(bridged: &[(&UnitCrate, &ExportedFn)]) -> String {
    let set: BTreeSet<&str> = bridged.iter().map(|(c, _)| c.folder.as_str()).collect();
    set.into_iter().collect::<Vec<_>>().join(", ")
}

fn same_file(manifest_file: &str, file: &str) -> bool {
    manifest_file.replace('\\', "/") == file
}

/// L'unité du manifeste couvre le fichier: c'est le fichier, un dossier qui le contient, ou l'unité
/// de l'obligation.
fn covers(manifest_unit: &str, file: &str, unit: Option<&str>) -> bool {
    let m = manifest_unit.replace('\\', "/");
    if m.is_empty() {
        return false;
    }
    let dir = if m.ends_with('/') {
        m.clone()
    } else {
        format!("{m}/")
    };
    m == file || unit == Some(m.as_str()) || file.starts_with(&dir)
}

fn fn_candidate(name: &str, entry: Option<&ExportedFn>) -> String {
    let args: Vec<String> = match entry {
        Some(f) if !f.params.is_empty() => {
            f.params.iter().map(|p| format!("<{}>", p.name)).collect()
        }
        Some(_) => Vec::new(),
        None => vec!["<arg>".to_string()],
    };
    json!({ "fn": name, "args": args }).to_string()
}

fn class_candidate(class: &str, method: &str) -> String {
    json!({
        "class": class,
        "ctor": [],
        "calls": [{ "method": method, "args": ["<arg>"] }],
    })
    .to_string()
}

fn error_candidate(owner: &str, statement: &str) -> String {
    let short: String = statement.chars().take(CANDIDATE_STATEMENT).collect();
    let hint = format!("<input that reaches: {short}>");
    match owner.split_once('.') {
        Some((class, method)) => json!({
            "class": class,
            "ctor": [],
            "calls": [{ "method": method, "args": [hint] }],
        })
        .to_string(),
        None => json!({ "fn": owner, "args": [hint] }).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn simple(ty: &str, message: &str) -> Thrown {
        Thrown::Simple {
            ty: ty.to_string(),
            message: message.to_string(),
        }
    }

    #[test]
    fn an_error_built_with_one_simple_literal_is_read() {
        assert_eq!(
            thrown("throw new Error('empty input')"),
            simple("Error", "empty input")
        );
        assert_eq!(
            thrown("throw new RangeError(\"not a number\");"),
            simple("RangeError", "not a number")
        );
        assert_eq!(
            thrown("throw TypeError( 'bad type' )"),
            simple("TypeError", "bad type")
        );
        assert_eq!(
            thrown("raise ValueError(\"bad value\")"),
            simple("ValueError", "bad value")
        );
        assert_eq!(
            thrown("raise errors.Bad('too bad')"),
            simple("errors.Bad", "too bad")
        );
        assert_eq!(simple_name("errors.Bad"), "Bad");
    }

    #[test]
    fn a_form_the_rule_does_not_read_is_unreadable() {
        for s in [
            "throw e",
            "throw new Error(msg)",
            "throw new Error(`bad ${x}`)",
            "raise ValueError(f'bad {x}')",
            "raise ValueError(rf\"bad {x}\")",
            "raise ValueError(b'bytes')",
            "throw new Error('it\\'s bad')",
            "raise ValueError('''bad''')",
            "throw new Error('unclosed)",
            "throw new Error('')",
            "throw new Error('a' + x)",
            "throw new Error('abc', { cause: e })",
            "raise ValueError('abc', 2)",
            "raise ValueError(\"a\" \"b\")",
            "raise ValueError('abc') from err",
            "throw new Error('abc').foo",
            "raise",
            "return 1",
        ] {
            assert!(
                matches!(thrown(s), Thrown::Unreadable(_)),
                "{s} must be unreadable"
            );
        }
    }

    #[test]
    fn a_short_message_is_read_because_it_is_compared_whole() {
        assert_eq!(thrown("throw new Error('no')"), simple("Error", "no"));
    }

    #[test]
    fn a_recorded_error_has_the_shape_of_its_language() {
        let ts = json!({"fn":"f","error":"not a number"});
        assert!(matches!(
            outcome(&ts, false),
            Outcome::Failed { ty: None, message } if message == "not a number"
        ));
        let object = json!({"error":{"name":"RangeError","message":"not a number"}});
        assert!(matches!(
            outcome(&object, false),
            Outcome::Failed { ty: Some(t), message } if t == "RangeError" && message == "not a number"
        ));
        let py = json!({"error":"ValueError: bad: really"});
        assert!(matches!(
            outcome(&py, true),
            Outcome::Failed { ty: Some(t), message } if t == "ValueError" && message == "bad: really"
        ));
        // Une chaîne sans `Type: ` n'est pas lisible en Python.
        assert!(matches!(
            outcome(&json!({"error":"no type here"}), true),
            Outcome::Opaque
        ));
        // Java et d'autres notent le type à part.
        let java = json!({"error":"bad","error_type":"IllegalArgumentException"});
        assert!(matches!(
            outcome(&java, false),
            Outcome::Failed { ty: Some(t), .. } if t == "IllegalArgumentException"
        ));
        assert!(matches!(
            outcome(&json!({"panic":"boom"}), false),
            Outcome::Opaque
        ));
        assert!(matches!(outcome(&json!({"ok":1}), false), Outcome::Passed));
    }

    #[test]
    fn the_unit_covers_its_file_its_folder_or_the_obligations_unit() {
        assert!(covers("src/parse.ts", "src/parse.ts", None));
        assert!(covers("src/", "src/parse.ts", None));
        assert!(covers("src", "src/parse.ts", None));
        assert!(covers("other", "src/x.ts", Some("other")));
        assert!(!covers("src/other.ts", "src/parse.ts", None));
        assert!(!covers("sr", "src/parse.ts", None));
        assert!(!covers("", "src/parse.ts", None));
    }

    #[test]
    fn a_class_case_aligns_only_when_every_call_has_a_result() {
        let ok = json!({"class":"C","calls":[{"method":"a"}],"results":[{"ok":true},{"ok":1}]});
        let ctor_failed = json!({"class":"C","calls":[{"method":"a"}],"results":[{"error":"x"}]});
        assert!(aligned(&ok));
        assert!(!aligned(&ctor_failed));
    }

    #[test]
    fn a_call_is_a_case_with_a_result_of_the_right_kind() {
        // Un cas de fonction sans `ok`, `error` ni `panic` n'a rien enregistré.
        assert!(!is_call(&json!({"fn":"f","args":[]}), "fn", "f"));
        assert!(is_call(&json!({"fn":"f","ok":null}), "fn", "f"));
        assert!(is_call(&json!({"fn":"f","error":"x"}), "fn", "f"));
        assert!(is_call(&json!({"fn":"f","panic":"x"}), "fn", "f"));
        assert!(!is_call(&json!({"fn":"g","ok":1}), "fn", "f"));
        // Un cas de classe sans `results`, ou avec des résultats vides, non plus.
        assert!(!is_call(&json!({"class":"C","calls":[]}), "class", "C"));
        assert!(!is_call(&json!({"class":"C","results":[]}), "class", "C"));
        assert!(is_call(
            &json!({"class":"C","results":[{"ok":true}]}),
            "class",
            "C"
        ));
    }

    #[test]
    fn a_file_is_compared_with_slashes_whatever_the_manifest_writes() {
        assert!(same_file("src\\parse.ts", "src/parse.ts"));
        assert!(same_file("src/parse.ts", "src/parse.ts"));
        assert!(!same_file("src/other.ts", "src/parse.ts"));
        assert!(!same_file("src/parse.tsx", "src/parse.ts"));
    }
}
