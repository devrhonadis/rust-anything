//! Les cas enregistrés, lus une fois: les cas de CLI, les cas HTTP et les cas de chaque crate
//! d'unité.
//!
//! Chaque format a un seul lecteur: `app::recorded_case` et `http::recorded_request` (le haut du
//! `.toml`, ce que `replay` lit aussi), et ici `cases.jsonl`. On n'ouvre que ce dont une règle se
//! sert: ni le dossier `fs.base` d'un cas, ni ses `.stdin`, `.body`, `.out`, `.effects`. Tout ce
//! qu'on ouvre passe par `open`: le fichier doit rester sous la racine une fois ses liens résolus
//! et être un fichier ordinaire (jamais un tube nommé, qui bloquerait). Ce qui est refusé n'est pas
//! lu et se retrouve dans `refused`, avec la raison.
//!
//! Un dossier de cas absent donne zéro cas, pas une erreur; un `.toml` de cas illisible comme cas
//! est une erreur, pour ne pas lire « aucun cas » à la place.

use std::collections::BTreeSet;
use std::path::Path;

use anyhow::{Context, Result};
use serde_json::Value;

use crate::app::{self, CASES_DIR, RecordedCase, RecordedStatus};
use crate::bridge::{MANIFEST, Manifest, SCHEMA};
use crate::http::{self, RecordedRequest};
use crate::walk::Canonical;

use super::super::stays_inside;

/// Le nom du fichier des cas d'une crate d'unité.
const CASES: &str = "cases.jsonl";

/// Ce que donne l'ouverture d'un fichier du dépôt.
pub(crate) enum Opened {
    /// Il n'existe pas (ni lui ni un lien): ce n'est pas un refus.
    Absent,
    Text(String),
    /// Il existe mais on ne l'a pas ouvert, avec pourquoi.
    Refused(String),
}

/// Comme `Opened`, pour les octets: un fichier qui n'est pas du texte se lit quand même.
pub(crate) enum OpenedBytes {
    Absent,
    Bytes(Vec<u8>),
    Refused(String),
}

/// Ouvre `rel` sous `root` (canonique), seulement s'il y reste une fois ses liens résolus et si
/// c'est un fichier ordinaire. Le seul endroit où cette garde est écrite: `open` en est le texte.
pub(crate) fn open_bytes(root: &Path, rel: &str) -> OpenedBytes {
    let path = root.join(rel);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return OpenedBytes::Absent,
        Err(e) => return OpenedBytes::Refused(format!("could not be examined: {e}")),
        Ok(_) => {}
    }
    if !stays_inside(root, rel) {
        return OpenedBytes::Refused("a link that leaves the repository".to_string());
    }
    match std::fs::metadata(&path) {
        Err(_) => return OpenedBytes::Refused("a link to nothing".to_string()),
        Ok(m) if !m.is_file() => return OpenedBytes::Refused("not a regular file".to_string()),
        Ok(_) => {}
    }
    match std::fs::read(&path) {
        Ok(bytes) => OpenedBytes::Bytes(bytes),
        Err(_) => OpenedBytes::Refused("could not be read".to_string()),
    }
}

/// Le texte de `rel`, sous la même garde que `open_bytes`.
pub(crate) fn open(root: &Path, rel: &str) -> Opened {
    match open_bytes(root, rel) {
        OpenedBytes::Absent => Opened::Absent,
        OpenedBytes::Refused(why) => Opened::Refused(why),
        OpenedBytes::Bytes(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Opened::Text(text),
            Err(_) => Opened::Refused("could not be read as text".to_string()),
        },
    }
}

/// Les noms des entrées de `rel` sous `root`, triés. Le dossier doit se résoudre sous la racine
/// avant d'être listé; un dossier absent n'a aucune entrée.
pub(crate) fn list(root: &Path, rel: &str) -> Result<Vec<String>, String> {
    let path = root.join(rel);
    match std::fs::symlink_metadata(&path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("could not be examined: {e}")),
        Ok(_) => {}
    }
    if !stays_inside(root, rel) {
        return Err("a link that leaves the repository".to_string());
    }
    if !path.is_dir() {
        return Err("not a folder".to_string());
    }
    let entries = std::fs::read_dir(&path).map_err(|e| format!("could not be listed: {e}"))?;
    let mut names = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("could not be listed: {e}"))?;
        match entry.file_name().into_string() {
            Ok(name) => names.push(name),
            // Un nom qui n'est pas de l'UTF-8 ne s'écrit pas dans un chemin relatif: on ne
            // rouvrirait pas l'entrée, alors que `replay` la lit. Le dossier entier est refusé,
            // jamais listé sans elle.
            Err(name) => {
                return Err(format!(
                    "holds an entry whose name is not UTF-8 (`{}`)",
                    name.to_string_lossy()
                ));
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Un cas d'une crate d'unité: sa ligne (à partir de 1) dans `cases.jsonl` et son contenu.
pub(crate) struct UnitCase {
    pub line: usize,
    pub value: Value,
}

/// Une crate `bridge` du dépôt, avec ses cas.
pub(crate) struct UnitCrate {
    /// `rust/<nom>`, relatif au dépôt.
    pub folder: String,
    pub manifest: Manifest,
    pub cases: Vec<UnitCase>,
}

impl UnitCrate {
    pub fn reference(&self, line: usize) -> String {
        format!("unit:{}:{line}", self.folder)
    }
}

pub(crate) struct Sources {
    pub cli: Vec<RecordedCase>,
    pub http: Vec<RecordedRequest>,
    /// La configuration de l'enregistrement de l'application, quand elle se lit.
    pub config: Option<app::Config>,
    pub units: Vec<UnitCrate>,
    /// Ce qu'on n'a pas ouvert: `chemin: raison`.
    pub refused: Vec<String>,
}

impl Sources {
    /// Lit les cas du dépôt `root` (déjà canonique).
    pub(crate) fn read(root: &Path) -> Result<Self> {
        // Une application commencée par `rust-anything new` range ses cas dans `spec/cases`, que
        // `replay` lit à la place de `rust/app-cases` (`app::cases_dir`). Le registre ne lit que
        // `rust/app-cases`: plutôt que de dire « aucun cas » d'un dépôt dont `replay` en rejoue,
        // la lecture s'arrête, et ce qui en dépend bloque.
        anyhow::ensure!(
            !crate::spec::is_new_app(root),
            "the recorded cases of this repository are in {} (an app started with `rust-anything new`), which the obligation registry does not read: it reads {CASES_DIR} only",
            crate::spec::CASES
        );
        let mut refused = Vec::new();
        let cli = toml_cases(root, CASES_DIR, &mut refused, |name, text| {
            app::recorded_case(name, text)
        })?;
        let http_dir = format!("{CASES_DIR}/{}", http::HTTP_DIR);
        let http = toml_cases(root, &http_dir, &mut refused, |name, text| {
            http::recorded_request(name, text)
        })?;
        let config_path = format!("{CASES_DIR}/{}", app::CONFIG_FILE);
        let config = match open(root, &config_path) {
            Opened::Text(text) => serde_json::from_str(&text).ok(),
            Opened::Refused(why) => {
                refused.push(format!("{config_path}: {why}"));
                None
            }
            Opened::Absent => None,
        };
        let units = unit_crates(root, &mut refused);
        Ok(Self {
            cli,
            http,
            config,
            units,
            refused: sorted_unique(refused),
        })
    }

    /// Toutes les références de cas qui existent, pour valider les liaisons.
    pub fn references(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        out.extend(self.cli.iter().map(|c| format!("cli:{}", c.name)));
        out.extend(self.http.iter().map(|c| format!("http:{}", c.name)));
        for unit in &self.units {
            out.extend(unit.cases.iter().map(|c| unit.reference(c.line)));
        }
        out
    }

    /// Les cas qui existent mais n'exercent rien: un cas marqué `skipped`.
    pub fn skipped(&self) -> BTreeSet<String> {
        self.cli
            .iter()
            .filter(|c| c.status == RecordedStatus::Skipped)
            .map(|c| format!("cli:{}", c.name))
            .collect()
    }
}

/// Les refus dans un ordre fixe, une seule ligne par refus: un même refus peut venir de deux
/// lectures, et l'ordre de `read_dir` dépend du système de fichiers.
fn sorted_unique(mut refused: Vec<String>) -> Vec<String> {
    refused.sort();
    refused.dedup();
    refused
}

/// Les `.toml` du dossier `dir` (sans descendre dans les sous-dossiers), lus par `parse`.
fn toml_cases<T>(
    root: &Path,
    dir: &str,
    refused: &mut Vec<String>,
    parse: impl Fn(&str, &str) -> Result<T>,
) -> Result<Vec<T>> {
    let names = match list(root, dir) {
        Ok(names) => names,
        Err(why) => {
            refused.push(format!("{dir}: {why}"));
            return Ok(Vec::new());
        }
    };
    let mut out = Vec::new();
    for file in names.iter().filter(|n| n.ends_with(".toml")) {
        let rel = format!("{dir}/{file}");
        match open(root, &rel) {
            // Un sous-dossier ou un tube nommé `x.toml` n'est pas un cas, mais on le dit: il est
            // refusé sans être ouvert, comme tout ce qui n'est pas lu.
            Opened::Absent => {}
            Opened::Refused(why) => refused.push(format!("{rel}: {why}")),
            Opened::Text(text) => {
                let name = file.strip_suffix(".toml").unwrap_or(file);
                out.push(parse(name, &text).with_context(|| format!("reading {rel}"))?);
            }
        }
    }
    Ok(out)
}

/// Les crates d'unité: `rust/*/rust-anything.json` de schéma `bridge@1` dont la racine désigne ce
/// dépôt. Un manifeste d'un autre schéma (`app-cases`, `app`), illisible ou qui désigne un autre
/// dépôt est ignoré: moins de cas lus, c'est plus d'obligations sans cas, le côté sûr.
fn unit_crates(root: &Path, refused: &mut Vec<String>) -> Vec<UnitCrate> {
    let names = match list(root, "rust") {
        Ok(names) => names,
        Err(why) => {
            refused.push(format!("rust: {why}"));
            return Vec::new();
        }
    };
    names
        .into_iter()
        .filter_map(|name| unit_crate(root, &name, refused))
        .collect()
}

fn unit_crate(root: &Path, name: &str, refused: &mut Vec<String>) -> Option<UnitCrate> {
    let folder = format!("rust/{name}");
    if !root.join(&folder).is_dir() {
        return None;
    }
    if !stays_inside(root, &folder) {
        refused.push(format!("{folder}: a link that leaves the repository"));
        return None;
    }
    let manifest_path = format!("{folder}/{MANIFEST}");
    let text = match open(root, &manifest_path) {
        Opened::Text(text) => text,
        Opened::Absent => return None,
        Opened::Refused(why) => {
            refused.push(format!("{manifest_path}: {why}"));
            return None;
        }
    };
    let schema = serde_json::from_str::<Value>(&text).ok()?;
    if schema.get("schema").and_then(Value::as_str) != Some(SCHEMA) {
        return None;
    }
    let manifest = Manifest::parse(&text, &root.join(&folder)).ok()?;
    if manifest.root.canonical().ok()?.as_path() != root {
        return None;
    }
    let cases_path = format!("{folder}/{CASES}");
    let cases = match open(root, &cases_path) {
        Opened::Text(text) => parse_cases(&text),
        Opened::Absent => Vec::new(),
        Opened::Refused(why) => {
            refused.push(format!("{cases_path}: {why}"));
            Vec::new()
        }
    };
    Some(UnitCrate {
        folder,
        manifest,
        cases,
    })
}

/// Les lignes de `cases.jsonl` qui sont des objets JSON; la ligne compte les lignes vides.
pub(crate) fn parse_cases(text: &str) -> Vec<UnitCase> {
    text.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .filter_map(|(i, l)| {
            let value = crate::harness::parse_deep(l).ok()?;
            value.is_object().then_some(UnitCase { line: i + 1, value })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_count_blank_ones_and_skip_what_is_not_an_object() {
        let cases = parse_cases("{\"fn\":\"a\"}\n\nnot json\n[1]\n{\"fn\":\"b\"}\n");
        let lines: Vec<usize> = cases.iter().map(|c| c.line).collect();
        assert_eq!(lines, vec![1, 5]);
    }

    #[test]
    fn refusals_are_sorted_and_listed_once() {
        let out = sorted_unique(vec![
            "rust/b: x".to_string(),
            "rust/a: y".to_string(),
            "rust/b: x".to_string(),
            "rust/a: x".to_string(),
        ]);
        assert_eq!(out, ["rust/a: x", "rust/a: y", "rust/b: x"]);
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rust-anything-sources-{}-{tag}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir.canonicalize().unwrap()
    }

    #[test]
    fn a_missing_file_is_absent_and_a_folder_is_not_a_regular_file() {
        let root = scratch("open");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("f"), "x").unwrap();
        assert!(matches!(open(&root, "nope"), Opened::Absent));
        assert!(matches!(open(&root, "f"), Opened::Text(t) if t == "x"));
        assert!(matches!(open(&root, "d"), Opened::Refused(w) if w == "not a regular file"));
    }

    #[test]
    fn listing_a_missing_folder_gives_nothing_and_a_file_is_refused() {
        let root = scratch("list");
        std::fs::write(root.join("f"), "x").unwrap();
        assert_eq!(list(&root, "nope"), Ok(Vec::new()));
        assert_eq!(list(&root, "f"), Err("not a folder".to_string()));
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_with_an_entry_whose_name_is_not_utf8_is_refused_whole() {
        // Une telle entrée ne se rouvre pas par un chemin relatif écrit en texte, et `replay` la
        // lit: la sauter en silence laisserait un fichier attendu hors de tout examen.
        use std::os::unix::ffi::OsStrExt;
        let root = scratch("not-utf8");
        std::fs::create_dir_all(root.join("d")).unwrap();
        std::fs::write(root.join("d/ok.txt"), "x").unwrap();
        assert_eq!(list(&root, "d"), Ok(vec!["ok.txt".to_string()]));
        let odd = std::ffi::OsStr::from_bytes(b"\xff.txt");
        // Un système de fichiers qui refuse ce nom (APFS) ne peut pas contenir le cas.
        if std::fs::write(root.join("d").join(odd), "x").is_err() {
            return;
        }
        let why = list(&root, "d").unwrap_err();
        assert!(why.contains("not UTF-8"), "{why}");
    }

    #[test]
    fn cases_kept_where_the_registry_does_not_read_them_are_an_error() {
        // `replay` lit `spec/cases` quand le dépôt est une application commencée par `new`
        // (`app::cases_dir`); le registre ne lit que `rust/app-cases`.
        let root = scratch("new-app");
        let cases = root.join(crate::spec::CASES);
        std::fs::create_dir_all(&cases).unwrap();
        std::fs::write(cases.join(app::CONFIG_FILE), "{}").unwrap();
        assert_ne!(app::cases_dir(&root), root.join(CASES_DIR));
        let err = match Sources::read(&root) {
            Ok(_) => panic!("cases the registry does not read were taken for no cases"),
            Err(e) => e.to_string(),
        };
        assert!(err.contains(crate::spec::CASES), "{err}");

        // Dès que `rust/app-cases` existe, `replay` lit ce dossier, et le registre aussi.
        std::fs::create_dir_all(root.join(CASES_DIR)).unwrap();
        assert_eq!(app::cases_dir(&root), root.join(CASES_DIR));
        assert!(Sources::read(&root).is_ok());
    }
}
