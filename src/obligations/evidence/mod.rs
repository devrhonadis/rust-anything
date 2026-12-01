//! Les preuves: pour chaque obligation du registre, les cas enregistrés qui l'exercent.
//!
//! Tout se lit dans des fichiers, rien ne s'exécute. Le sens dangereux est un faux « couvert »:
//! dans le doute, l'obligation reste `uncovered`, avec une note qui dit pourquoi et un cas
//! candidat à enregistrer. Rien ne bloque encore (`lift` et `gate` sont une autre étape).
//!
//! Trois états. `matched`: une règle automatique a lu le lien dans les fichiers (son nom est
//! dans `rule`). `declared`: une personne a lié des cas dans `rust/obligations-bindings.toml`.
//! `uncovered`: aucun des deux.
//!
//! Les règles automatiques, en une ligne chacune (le détail est en tête de chaque module):
//! `cli-command` (les premiers mots de `args`, à partir de `args[0]`), `cli-flag` (écrit là où il
//! ne peut pas être la valeur d'une option), `cli-env` (valeur non vide), `http-route` (réponse
//! 2xx, seule route possible), `http-port`, `unit-fn`, `unit-class`, `unit-method` et
//! `error-message` (message et type égaux, pas inclus). Un cas qui affiche l'aide ou la version
//! n'exerce rien. Seuls les fichiers dont une règle se sert sont ouverts, et seulement s'ils
//! restent sous la racine une fois leurs liens résolus; ce qui est refusé est listé.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::walk::Canonical;

use super::{Family, Ledger, Obligation, SHOWN_UNRESOLVED};

mod bindings;
mod cli;
mod lens;
mod routes;
mod sources;
mod unit;

pub(crate) use lens::{CliProbe, Digest, HttpProbe, Lens};
pub(crate) use sources::{Opened, OpenedBytes, Sources, list, open, open_bytes, parse_cases};
pub(crate) use unit::exports_without_case;

/// Version du format des preuves.
pub const EVIDENCE_SCHEMA: &str = "rust-anything/evidence@1";
/// Où `--write` range les preuves, depuis la racine du dépôt.
pub const EVIDENCE_FILE: &str = "rust/OBLIGATIONS.evidence.json";
/// Le fichier des liaisons déclarées, depuis la racine du dépôt.
pub const BINDINGS_FILE: &str = "rust/obligations-bindings.toml";

/// Nombre maximal de cas cités par obligation; `case_count` donne le total.
const SHOWN_CASES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Link {
    /// Une règle automatique a lié des cas.
    Matched,
    /// Une personne a lié des cas.
    Declared,
    /// Aucun cas lié.
    Uncovered,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    pub id: String,
    pub family: Family,
    pub state: Link,
    /// La règle qui a lié les cas, ou `binding`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    /// Au plus cinq références, triées: `cli:<nom>`, `http:<nom>`, `unit:<crate>:<ligne>`.
    pub cases: Vec<String>,
    pub case_count: usize,
    /// Pourquoi l'obligation n'a pas de cas, quand une règle a regardé.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Une ligne `--inputs` qui enregistrerait un cas pour l'obligation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FamilyTotals {
    pub family: Family,
    pub total: usize,
    pub matched: usize,
    pub declared: usize,
    pub uncovered: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnitSource {
    pub folder: String,
    pub unit: String,
    pub cases: usize,
}

/// Ce que l'on a lu pour établir les preuves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EvidenceSources {
    pub cli_cases: usize,
    pub http_cases: usize,
    pub units: Vec<UnitSource>,
    /// Ce qu'on n'a pas ouvert (`chemin: raison`): un lien qui sort du dépôt, un fichier qui n'en
    /// est pas un.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Evidence {
    pub schema: String,
    pub sources: EvidenceSources,
    pub families: Vec<FamilyTotals>,
    pub entries: Vec<Entry>,
}

/// Ce qu'une règle conclut d'une obligation.
pub(super) struct Verdict {
    pub rule: Option<&'static str>,
    pub cases: BTreeSet<String>,
    pub note: Option<String>,
    pub candidate: Option<String>,
}

impl Verdict {
    /// Une règle a lié ces cas; il y en a au moins un.
    pub fn matched(rule: &'static str, cases: BTreeSet<String>) -> Self {
        debug_assert!(!cases.is_empty());
        Self {
            rule: Some(rule),
            cases,
            note: None,
            candidate: None,
        }
    }

    pub fn uncovered(note: impl Into<String>, candidate: Option<String>) -> Self {
        Self {
            rule: None,
            cases: BTreeSet::new(),
            note: Some(note.into()),
            candidate,
        }
    }

    fn is_matched(&self) -> bool {
        self.rule.is_some() && !self.cases.is_empty()
    }
}

/// Le fichier d'une obligation: ce qui précède le dernier `:` de son site.
pub(super) fn file_of(o: &Obligation) -> String {
    o.site
        .rsplit_once(':')
        .map_or(o.site.as_str(), |(file, _)| file)
        .to_string()
}

/// Les trois premiers cas d'un ensemble, pour une note.
pub(super) fn cite(cases: &BTreeSet<String>) -> String {
    let shown: Vec<&str> = cases.iter().take(3).map(String::as_str).collect();
    let more = cases.len().saturating_sub(shown.len());
    let list = shown.join(", ");
    if more > 0 {
        format!("{list} (and {more} more)")
    } else {
        list
    }
}

/// Les preuves des obligations de `ledger` dans le dépôt `root`. Un dossier de cas absent donne
/// zéro cas, pas une erreur; un fichier de liaisons faux est une erreur.
pub fn evidence(root: &Path, ledger: &Ledger) -> Result<Evidence> {
    let root = root
        .canonical()
        .with_context(|| format!("finding the cases of {}", root.display()))?;
    let sources = Sources::read(&root)?;
    let ids: BTreeSet<&str> = ledger.obligations.iter().map(|o| o.id.as_str()).collect();
    let declared = bindings::read(&root, &ids, &sources.references(), &sources.skipped())?;

    let units = unit::Index::new(&sources.units, ledger);
    let cli = cli::Index::new(ledger, &sources.cli);
    let http = routes::Index::new(ledger, &sources.http, sources.config.as_ref());

    let mut entries = Vec::with_capacity(ledger.obligations.len());
    for o in &ledger.obligations {
        let verdict = match o.family {
            Family::Export => units.export(o),
            Family::ErrorPath => units.error(o),
            Family::Command => cli.command(o),
            Family::Flag => cli.flag(o),
            Family::Route => http.route(o),
            Family::Env => env(&cli, &http, o),
        };
        entries.push(entry(o, verdict, declared.get(&o.id)));
    }

    let families = Family::ALL
        .iter()
        .map(|&family| totals(family, &entries))
        .collect();
    Ok(Evidence {
        schema: EVIDENCE_SCHEMA.to_string(),
        sources: EvidenceSources {
            cli_cases: sources.cli.len(),
            http_cases: sources.http.len(),
            units: sources
                .units
                .iter()
                .map(|u| UnitSource {
                    folder: u.folder.clone(),
                    unit: u.manifest.unit.clone(),
                    cases: u.cases.len(),
                })
                .collect(),
            refused: sources.refused.clone(),
        },
        families,
        entries,
    })
}

/// Une variable d'environnement se lit dans les cas de CLI; `PORT` aussi dans ceux du serveur.
fn env(cli: &cli::Index, http: &routes::Index, o: &Obligation) -> Verdict {
    let from_cli = cli.env(o);
    if o.name != "PORT" {
        return from_cli;
    }
    let from_http = http.port(o);
    match (from_cli.is_matched(), from_http.is_matched()) {
        (true, true) => Verdict {
            rule: from_cli.rule,
            cases: from_cli.cases.into_iter().chain(from_http.cases).collect(),
            note: None,
            candidate: None,
        },
        (true, false) => from_cli,
        (false, true) => from_http,
        (false, false) => Verdict::uncovered(
            format!(
                "{}; {}",
                from_cli.note.unwrap_or_default(),
                from_http.note.unwrap_or_default()
            ),
            from_cli.candidate,
        ),
    }
}

fn entry(o: &Obligation, verdict: Verdict, declared: Option<&BTreeSet<String>>) -> Entry {
    let (state, rule, cases, note, candidate) = if verdict.is_matched() {
        let mut cases = verdict.cases;
        cases.extend(declared.into_iter().flatten().cloned());
        (
            Link::Matched,
            verdict.rule.map(str::to_string),
            cases,
            None,
            None,
        )
    } else if let Some(cases) = declared {
        (
            Link::Declared,
            Some("binding".to_string()),
            cases.clone(),
            None,
            None,
        )
    } else {
        (
            Link::Uncovered,
            None,
            BTreeSet::new(),
            verdict.note,
            verdict.candidate,
        )
    };
    let case_count = cases.len();
    Entry {
        id: o.id.clone(),
        family: o.family,
        state,
        rule,
        cases: cases.into_iter().take(SHOWN_CASES).collect(),
        case_count,
        note,
        candidate,
    }
}

fn totals(family: Family, entries: &[Entry]) -> FamilyTotals {
    let count = |state: Link| {
        entries
            .iter()
            .filter(|e| e.family == family && e.state == state)
            .count()
    };
    let (matched, declared, uncovered) = (
        count(Link::Matched),
        count(Link::Declared),
        count(Link::Uncovered),
    );
    FamilyTotals {
        family,
        total: matched + declared + uncovered,
        matched,
        declared,
        uncovered,
    }
}

/// Écrit les preuves dans `rust/OBLIGATIONS.evidence.json` du dépôt `root` (JSON indenté, retour à
/// la ligne final) et rend le chemin écrit.
pub fn write_evidence(root: &Path, evidence: &Evidence) -> Result<PathBuf> {
    let root = root
        .canonical()
        .with_context(|| format!("finding {}", root.display()))?;
    let path = root.join(EVIDENCE_FILE);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    }
    let json = serde_json::to_string_pretty(evidence)?;
    std::fs::write(&path, format!("{json}\n"))
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(path)
}

impl Evidence {
    /// Les obligations sans cas, dans l'ordre du registre.
    pub fn uncovered(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| e.state == Link::Uncovered)
    }
}

/// Le rapport pour un humain: une ligne par famille, puis les obligations sans cas avec leur note
/// et leur cas candidat.
pub fn evidence_text(evidence: &Evidence) -> String {
    let mut out = String::new();
    let _ = render(&mut out, evidence);
    out
}

fn render(out: &mut String, evidence: &Evidence) -> std::fmt::Result {
    let s = &evidence.sources;
    writeln!(
        out,
        "Recorded cases for the obligations ({} CLI, {} HTTP, {} unit crate{})\n",
        s.cli_cases,
        s.http_cases,
        s.units.len(),
        if s.units.len() == 1 { "" } else { "s" }
    )?;
    for f in evidence.families.iter().filter(|f| f.total > 0) {
        writeln!(
            out,
            "{:<10}  {} matched / {} declared / {} uncovered of {}",
            f.family.label(),
            f.matched,
            f.declared,
            f.uncovered,
            f.total
        )?;
    }
    if !s.refused.is_empty() {
        writeln!(out, "\nNot read (left out of the cases above):")?;
        for r in &s.refused {
            writeln!(out, "  {r}")?;
        }
    }
    let uncovered: Vec<&Entry> = evidence.uncovered().collect();
    if !uncovered.is_empty() {
        writeln!(out, "\nWithout a recorded case:")?;
        for e in uncovered.iter().take(SHOWN_UNRESOLVED) {
            writeln!(out, "  {}", e.id)?;
            if let Some(note) = &e.note {
                writeln!(out, "    {note}")?;
            }
            if let Some(candidate) = &e.candidate {
                writeln!(out, "    candidate: {candidate}")?;
            }
        }
        let more = uncovered.len().saturating_sub(SHOWN_UNRESOLVED);
        if more > 0 {
            writeln!(out, "  ... and {more} more (see --json)")?;
        }
    }
    writeln!(
        out,
        "\n{} of {} obligations have no recorded case",
        uncovered.len(),
        evidence.entries.len()
    )
}

/// Le bloc que `app record` affiche après un enregistrement: combien d'obligations n'ont pas de
/// cas, les premières, et où trouver les candidats. Une ligne de note quand le registre ou les
/// liaisons ne se lisent pas: l'enregistrement reste un succès.
pub fn after_record(repo: &Path) -> String {
    const FIRST: usize = 10;
    let built = super::ledger(repo, None).and_then(|ledger| evidence(repo, &ledger));
    match built {
        Err(e) => {
            let why = format!("{e:#}");
            let first = why.lines().next().unwrap_or_default();
            format!("Obligations without a recorded case: not checked ({first})\n")
        }
        Ok(ev) => {
            let uncovered: Vec<&Entry> = ev.uncovered().collect();
            let mut out = format!(
                "Obligations without a recorded case: {} of {}\n",
                uncovered.len(),
                ev.entries.len()
            );
            if uncovered.is_empty() {
                return out;
            }
            for e in uncovered.iter().take(FIRST) {
                let _ = writeln!(out, "  {}", e.id);
            }
            if uncovered.len() > FIRST {
                let _ = writeln!(out, "  ... and {} more", uncovered.len() - FIRST);
            }
            out.push_str("run `rust-anything obligations --evidence` for candidates\n");
            out
        }
    }
}

/// Les familles d'un résumé, pour les tests.
#[cfg(test)]
fn by_family(
    evidence: &Evidence,
) -> std::collections::BTreeMap<&'static str, (usize, usize, usize)> {
    evidence
        .families
        .iter()
        .map(|f| (f.family.label(), (f.matched, f.declared, f.uncovered)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obligation(id: &str, family: Family) -> Obligation {
        Obligation {
            id: id.to_string(),
            family,
            name: id.to_string(),
            site: "a.ts:1".to_string(),
            unit: None,
            detail: None,
        }
    }

    #[test]
    fn a_declared_binding_adds_to_a_matched_obligation_and_stands_alone_otherwise() {
        let o = obligation("x", Family::Export);
        let declared: BTreeSet<String> = ["cli:b".to_string()].into_iter().collect();
        let matched = Verdict::matched(
            "unit-fn",
            ["unit:rust/c:1".to_string()].into_iter().collect(),
        );
        let e = entry(&o, matched, Some(&declared));
        assert_eq!(e.state, Link::Matched);
        assert_eq!(e.rule.as_deref(), Some("unit-fn"));
        assert_eq!(e.cases, vec!["cli:b", "unit:rust/c:1"]);

        let e = entry(&o, Verdict::uncovered("why", None), Some(&declared));
        assert_eq!(e.state, Link::Declared);
        assert_eq!(e.rule.as_deref(), Some("binding"));
        assert!(e.note.is_none() && e.candidate.is_none());

        let e = entry(&o, Verdict::uncovered("why", Some("{}".into())), None);
        assert_eq!(e.state, Link::Uncovered);
        assert_eq!(e.note.as_deref(), Some("why"));
        assert_eq!(e.candidate.as_deref(), Some("{}"));
    }

    #[test]
    fn cases_are_capped_at_five_sorted_with_the_total_kept() {
        let o = obligation("x", Family::Export);
        let all: BTreeSet<String> = (1..=8).map(|i| format!("cli:c{i}")).collect();
        let e = entry(&o, Verdict::matched("cli-env", all), None);
        assert_eq!(e.case_count, 8);
        assert_eq!(
            e.cases,
            vec!["cli:c1", "cli:c2", "cli:c3", "cli:c4", "cli:c5"]
        );
    }

    #[test]
    fn the_totals_count_each_state_per_family() {
        let o = |id: &str, family| obligation(id, family);
        let entries = vec![
            entry(
                &o("a", Family::Export),
                Verdict::matched("unit-fn", ["cli:x".to_string()].into()),
                None,
            ),
            entry(&o("b", Family::Export), Verdict::uncovered("n", None), None),
            entry(&o("c", Family::Env), Verdict::uncovered("n", None), None),
        ];
        let ev = Evidence {
            schema: EVIDENCE_SCHEMA.to_string(),
            sources: EvidenceSources {
                cli_cases: 0,
                http_cases: 0,
                units: Vec::new(),
                refused: vec!["rust/app-cases/x.toml: a link that leaves the repository".into()],
            },
            families: Family::ALL.iter().map(|&f| totals(f, &entries)).collect(),
            entries,
        };
        let by = by_family(&ev);
        assert_eq!(by["export"], (1, 0, 1));
        assert_eq!(by["env"], (0, 0, 1));
        assert_eq!(by["route"], (0, 0, 0));
        let text = evidence_text(&ev);
        assert!(
            text.contains("export      1 matched / 0 declared / 1 uncovered of 2"),
            "{text}"
        );
        assert!(!text.contains("route"), "{text}");
        assert!(
            text.contains(
                "Not read (left out of the cases above):\n  rust/app-cases/x.toml: a link"
            ),
            "{text}"
        );
        assert!(
            text.contains("2 of 3 obligations have no recorded case"),
            "{text}"
        );
    }

    #[test]
    fn the_text_caps_the_uncovered_list_and_points_to_json() {
        let entries: Vec<Entry> = (0..SHOWN_UNRESOLVED + 3)
            .map(|i| {
                entry(
                    &obligation(&format!("env:V{i}"), Family::Env),
                    Verdict::uncovered("n", None),
                    None,
                )
            })
            .collect();
        let ev = Evidence {
            schema: EVIDENCE_SCHEMA.to_string(),
            sources: EvidenceSources {
                cli_cases: 0,
                http_cases: 0,
                units: Vec::new(),
                refused: Vec::new(),
            },
            families: Family::ALL.iter().map(|&f| totals(f, &entries)).collect(),
            entries,
        };
        let text = evidence_text(&ev);
        assert!(!text.contains("Not read"), "{text}");
        assert!(text.contains("... and 3 more (see --json)"), "{text}");
        assert!(text.contains("env:V0") && !text.contains(&format!("env:V{}", SHOWN_UNRESOLVED)));
    }

    #[test]
    fn a_citation_shows_three_cases_and_counts_the_rest() {
        let cases: BTreeSet<String> = (1..=5).map(|i| format!("cli:c{i}")).collect();
        assert_eq!(cite(&cases), "cli:c1, cli:c2, cli:c3 (and 2 more)");
        let one: BTreeSet<String> = ["cli:a".to_string()].into();
        assert_eq!(cite(&one), "cli:a");
    }

    #[test]
    fn the_file_of_an_obligation_is_its_site_without_the_line() {
        let mut o = obligation("x", Family::Export);
        o.site = "src/a b/c.ts:12".to_string();
        assert_eq!(file_of(&o), "src/a b/c.ts");
    }
}
