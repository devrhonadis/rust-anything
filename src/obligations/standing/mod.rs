//! Ce qui empêche `app lift`: l'état des obligations du dépôt, une fois les décisions humaines
//! comptées. Le registre dit ce que l'original offre, les preuves disent ce que les cas
//! enregistrés exercent, et ce module dit ce qui reste à une personne à décider.
//!
//! Trois choses bloquent, sans exception de langage ni de forme d'appli:
//! 1. une obligation sans cas enregistré que personne n'a levée (`waive`);
//! 2. une famille dont l'état n'est pas `complete` et qu'aucune attestation à jour ne couvre
//!    (`attest`): ce que le registre ne voit pas, c'est la personne qui le signe;
//! 3. un fichier attendu d'un cas enregistré qui contient un joker de lignes `...`, ou qu'on n'a
//!    pas pu ouvrir pour le savoir.
//!
//! Chaque décision est un ADR dans `rust/DECISIONS.md` et une entrée de
//! `rust/obligations-decisions.toml`. Le sens dangereux est un faux « rien ne bloque »: une
//! attestation se périme dès que l'empreinte de la famille change, un joker levé se reconnaît à
//! son contenu, et ce qu'on ne sait pas lire reste bloquant.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Serialize;

use super::evidence::{self, Evidence, Lens, Sources};
use super::{Completeness, Family, Ledger};
use crate::lang::Lang;
use crate::walk::Canonical;

mod act;
mod adr;
mod decisions;
mod fallbacks;
mod wildcard;

pub use act::{Attested as AttestOutcome, Waived as WaiveOutcome, attest, waive};
pub use adr::ADR_FILE;
pub use decisions::{Attest, DECISIONS_FILE, Decisions, Waive};
use fallbacks::{Class, Judged};
pub use fallbacks::{
    FALLBACKS_SCHEMA, Options as FallbacksOptions, Report as FallbacksReport,
    STORED_FILE as FALLBACKS_FILE, run as run_fallbacks, text as fallbacks_text,
};

/// Version du format de l'état.
pub const STANDING_SCHEMA: &str = "rust-anything/standing@1";
/// Nombre d'éléments montrés par groupe dans le texte; le JSON les liste tous.
const SHOWN: usize = 50;
/// La fin que `lift_blockers` met à chacune de ses lignes (après `obligations <repo> `). Un
/// lecteur qui doit reconnaître une telle ligne (le serveur MCP) cherche ce texte, au lieu d'en
/// recopier un autre: une phrase changée ici change ce qu'il reconnaît.
pub const LISTS_THEM_ALL: &str = "--check` lists them all";
/// Nombre d'identifiants cités par ligne de blocage de `lift`.
const CITED: usize = 10;

/// L'état des obligations d'un dépôt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Standing {
    pub schema: String,
    pub language: Lang,
    /// Ce qui empêche `app lift`.
    pub blocking: Blocking,
    /// Les éléments qu'une décision lève, avec son ADR.
    pub waived: Vec<WaivedItem>,
    /// Les familles dont l'attestation est à jour.
    pub attested: Vec<AttestedFamily>,
    /// Ce qu'une décision nomme et qui n'existe plus, ou qui n'a plus à être levé.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Blocking {
    pub uncovered: Vec<Uncovered>,
    pub families: Vec<UnattestedFamily>,
    pub wildcards: Vec<WildcardItem>,
    /// Ce que le front door a rendu à l'original et que rien n'explique.
    pub fallbacks: Vec<FallbackItem>,
}

/// Une obligation sans cas enregistré.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Uncovered {
    pub id: String,
    pub family: Family,
    /// Pourquoi les règles n'ont rien lié, quand une règle a regardé.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Une ligne `--inputs` qui enregistrerait un cas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub candidate: Option<String>,
}

/// Une famille qui n'est pas `complete` et qu'aucune attestation à jour ne couvre.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct UnattestedFamily {
    pub family: Family,
    pub state: Completeness,
    pub obligations: usize,
    /// Les sites que le registre n'a pas pu énumérer.
    pub unlisted: usize,
    /// Pourquoi la famille n'est pas complète, selon le registre.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// L'attestation qui ne correspond plus au registre, quand il y en a une.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stale: Option<StaleAttestation>,
}

/// Ce qu'une attestation périmée disait de la famille.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StaleAttestation {
    pub adr: String,
    pub state: Completeness,
    pub obligations: usize,
    pub unlisted: usize,
}

/// Un fichier attendu avec un joker de lignes, ou qu'on n'a pas pu ouvrir.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WildcardItem {
    pub id: String,
    pub case: String,
    pub field: String,
    /// Pourquoi le fichier n'est pas ouvert: un tel élément ne se lève pas.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unread: Option<String>,
}

/// Une entrée du journal des fallbacks que ni un cas enregistré ni le registre n'explique.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct FallbackItem {
    pub id: String,
    /// `cli`, `http`, `skipped` ou `truncated` (les deux derniers: on n'en sait que la taille).
    pub kind: String,
    /// La ligne de commande ou la requête.
    pub entry: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u16>,
    /// Pourquoi le registre ne l'explique pas.
    pub why: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WaivedItem {
    pub id: String,
    pub adr: String,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AttestedFamily {
    pub family: Family,
    pub adr: String,
    pub state: Completeness,
    pub obligations: usize,
    pub unlisted: usize,
}

impl Standing {
    /// Combien d'éléments bloquent.
    pub fn blocking_count(&self) -> usize {
        self.blocking.uncovered.len()
            + self.blocking.families.len()
            + self.blocking.wildcards.len()
            + self.blocking.fallbacks.len()
    }

    /// Quelque chose empêche-t-il `app lift`?
    pub fn blocks(&self) -> bool {
        self.blocking_count() > 0
    }
}

/// Tout ce qu'il faut lire pour juger un dépôt, lu une fois.
pub(super) struct World {
    root: PathBuf,
    ledger: Ledger,
    evidence: Evidence,
    wildcards: Vec<wildcard::Found>,
    decisions: Decisions,
    /// Les règles qui lient un cas, pour juger une entrée du journal des fallbacks.
    lens: Lens,
    /// Les entrées rangées dans `rust/obligations-fallbacks.jsonl`, jugées aujourd'hui.
    fallbacks: Vec<Judged>,
}

impl World {
    /// Lit le dépôt `repo`: les décisions d'abord (un fichier faux est une erreur avant tout
    /// calcul), puis le registre avec le langage détecté, les preuves et les cas. Le langage n'est
    /// jamais forcé: `lift` ne le force pas non plus.
    pub(super) fn load(repo: &Path) -> Result<Self> {
        let root = repo
            .canonical()
            .with_context(|| format!("no folder {}", repo.display()))?;
        let decisions = decisions::read(&root)?;
        let ledger = super::ledger(&root, None)?;
        let evidence = evidence::evidence(&root, &ledger)?;
        let sources = Sources::read(&root)?;
        let wildcards = wildcard::scan(&root, &sources);
        // Le fichier rangé est lu strictement: une faute est une erreur, jamais « rien ne bloque ».
        let stored = fallbacks::stored(&root)?;
        let lens = Lens::load(&root, &ledger)?;
        let fallbacks = fallbacks::judge(&lens, &ledger, &BTreeSet::new(), stored, false);
        Ok(Self {
            root,
            ledger,
            evidence,
            wildcards,
            decisions,
            lens,
            fallbacks,
        })
    }

    /// Ce que la famille est aujourd'hui, pour l'attester ou juger l'attestation.
    pub(super) fn snapshot(&self, family: Family) -> Option<Snapshot> {
        let report = self.ledger.families.iter().find(|f| f.family == family)?;
        // L'identifiant et son `detail` (alias d'un drapeau, gestionnaire d'une route...): changer
        // un alias change ce que la personne a lu, donc l'empreinte. Aucun détecteur n'y met un
        // numéro de ligne, et `reason` de la famille cite le premier site (`first at f:12`), qui
        // bougerait avec les lignes: elle reste hors de l'empreinte.
        let mut ids: Vec<(&str, String)> = self
            .ledger
            .obligations
            .iter()
            .filter(|o| o.family == family)
            .map(|o| {
                let detail = o.detail.as_deref().unwrap_or_default();
                (o.id.as_str(), detail.replace(['\n', '\r', '\t'], " "))
            })
            .collect();
        ids.sort_unstable();
        // Un site sans numéro de ligne: le fichier et la raison, avec leur multiplicité.
        let mut sites: Vec<String> = self
            .ledger
            .unresolved
            .iter()
            .filter(|u| u.family == family)
            .map(|u| {
                let file = u.site.rsplit_once(':').map_or(u.site.as_str(), |(f, _)| f);
                format!("{file}\t{}", u.reason)
            })
            .collect();
        sites.sort_unstable();
        let mut text = format!("state={}\n", report.completeness.label());
        for (id, detail) in &ids {
            let _ = writeln!(text, "id={id}\tdetail={detail}");
        }
        for site in &sites {
            let _ = writeln!(text, "site={site}");
        }
        Some(Snapshot {
            family,
            state: report.completeness,
            obligations: ids.len(),
            unlisted: sites.len(),
            reason: report.reason.clone(),
            fingerprint: fnv16(text.as_bytes()),
        })
    }

    /// Ce qui bloquerait sans aucune levée, avec son genre: les obligations sans cas et les jokers
    /// qu'on a lus. Un fichier qu'on n'a pas ouvert n'en fait pas partie: il ne se lève pas.
    pub(super) fn waivable(&self) -> BTreeSet<&str> {
        let mut out: BTreeSet<&str> = self.evidence.uncovered().map(|e| e.id.as_str()).collect();
        out.extend(
            self.wildcards
                .iter()
                .filter(|w| w.unread.is_none())
                .map(|w| w.id.as_str()),
        );
        out.extend(
            self.fallbacks
                .iter()
                .filter(|j| j.blocks())
                .map(|j| j.id.as_str()),
        );
        out
    }

    fn standing(&self) -> Standing {
        let waived = self.decisions.waived();
        let mut blocking = Blocking::default();
        let mut held = Vec::new();
        for e in self.evidence.uncovered() {
            match waived.get(e.id.as_str()) {
                Some(w) => held.push(waived_item(&e.id, w)),
                None => blocking.uncovered.push(Uncovered {
                    id: e.id.clone(),
                    family: e.family,
                    note: e.note.clone(),
                    candidate: e.candidate.clone(),
                }),
            }
        }
        for w in &self.wildcards {
            let item = WildcardItem {
                id: w.id.clone(),
                case: w.case.clone(),
                field: w.field.clone(),
                unread: w.unread.clone(),
            };
            match waived.get(w.id.as_str()) {
                Some(d) if w.unread.is_none() => held.push(waived_item(&w.id, d)),
                _ => blocking.wildcards.push(item),
            }
        }
        let mut notes = self.waiver_notes(&waived);
        for j in &self.fallbacks {
            match &j.class {
                Class::Outside { why } => match waived.get(j.id.as_str()) {
                    Some(w) => held.push(waived_item(&j.id, w)),
                    None => blocking.fallbacks.push(FallbackItem {
                        id: j.id.clone(),
                        kind: j.entry.kind_name().to_string(),
                        entry: j.entry.summary(),
                        status: j.entry.status,
                        why: why.clone(),
                    }),
                },
                Class::Explained { by, .. } => notes.push(format!(
                    "`{}` ({}) is explained by the registry now ({by}): it no longer blocks",
                    j.id,
                    j.entry.summary()
                )),
                Class::Recorded => notes.push(format!(
                    "`{}` ({}) has a recorded case now: it no longer blocks",
                    j.id,
                    j.entry.summary()
                )),
                Class::Refused => {}
            }
        }
        let mut attested = Vec::new();
        for report in &self.ledger.families {
            let family = report.family;
            let latest = self.decisions.attestation(family);
            if report.completeness == Completeness::Complete {
                if let Some(a) = latest {
                    notes.push(format!(
                        "{} is complete now: its attestation ({}) is no longer needed",
                        family.label(),
                        a.adr
                    ));
                }
                continue;
            }
            let Some(now) = self.snapshot(family) else {
                continue;
            };
            match latest {
                Some(a) if a.fingerprint == now.fingerprint => attested.push(AttestedFamily {
                    family,
                    adr: a.adr.clone(),
                    state: a.state,
                    obligations: a.obligations,
                    unlisted: a.unlisted,
                }),
                other => blocking.families.push(UnattestedFamily {
                    family,
                    state: now.state,
                    obligations: now.obligations,
                    unlisted: now.unlisted,
                    reason: now.reason,
                    stale: other.map(|a| StaleAttestation {
                        adr: a.adr.clone(),
                        state: a.state,
                        obligations: a.obligations,
                        unlisted: a.unlisted,
                    }),
                }),
            }
        }
        Standing {
            schema: STANDING_SCHEMA.to_string(),
            language: self.ledger.language,
            blocking,
            waived: held,
            attested,
            notes,
        }
    }

    /// Les identifiants levés qui ne lèvent plus rien: l'obligation a un cas, ou n'existe plus.
    fn waiver_notes(&self, waived: &BTreeMap<&str, &Waive>) -> Vec<String> {
        let blocking = self.waivable();
        let known: BTreeSet<&str> = self
            .ledger
            .obligations
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        let stored: BTreeSet<&str> = self.fallbacks.iter().map(|j| j.id.as_str()).collect();
        let mut notes = Vec::new();
        for (id, w) in waived {
            if blocking.contains(id) {
                continue;
            }
            notes.push(if stored.contains(id) {
                format!(
                    "`{id}` is waived ({}) but a recorded case or the registry explains it now: the waiver holds nothing",
                    w.adr
                )
            } else if id.starts_with("fallback:") {
                format!(
                    "`{id}` is waived ({}) but is no longer in {}: the waiver holds nothing",
                    w.adr,
                    fallbacks::STORED_FILE
                )
            } else if known.contains(id) {
                format!(
                    "`{id}` is waived ({}) but has a recorded case now: the waiver holds nothing",
                    w.adr
                )
            } else {
                format!(
                    "`{id}` is waived ({}) but is no longer in the ledger or the recorded cases: the waiver holds nothing",
                    w.adr
                )
            });
        }
        notes
    }
}

fn waived_item(id: &str, w: &Waive) -> WaivedItem {
    WaivedItem {
        id: id.to_string(),
        adr: w.adr.clone(),
        reason: w.reason.clone(),
    }
}

/// L'état d'une famille au moment où on la regarde.
pub(super) struct Snapshot {
    pub family: Family,
    pub state: Completeness,
    pub obligations: usize,
    pub unlisted: usize,
    pub reason: Option<String>,
    /// Hachage de l'état, des identifiants triés des obligations et des sites non énumérés sans
    /// leur numéro de ligne: décaler les lignes de la source ne le change pas.
    pub fingerprint: String,
}

/// Le hachage FNV-1a 64 bits de `bytes`, en 16 chiffres hexadécimaux: le même d'une plateforme et
/// d'une version de Rust à l'autre, contrairement à `DefaultHasher`.
pub(super) fn fnv16(bytes: &[u8]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Ce qui empêche `app lift` dans le dépôt `repo`. Un fichier de décisions ou de liaisons faux est
/// une erreur: aucune décision n'est appliquée sur un fichier qu'on ne sait pas lire.
pub fn standing(repo: &Path) -> Result<Standing> {
    Ok(World::load(repo)?.standing())
}

/// Les identifiants levés par `rust/obligations-decisions.toml` du dépôt `repo`, pour `gate`. Un
/// fichier absent ne lève rien; un fichier faux est une erreur.
pub(crate) fn waived_ids(repo: &Path) -> Result<BTreeSet<String>> {
    let root = repo
        .canonical()
        .with_context(|| format!("no folder {}", repo.display()))?;
    Ok(decisions::read(&root)?
        .waived()
        .keys()
        .map(|id| (*id).to_string())
        .collect())
}

/// Les phrases que `app lift` ajoute à ses blocages: une par groupe, avec la commande qui débloque.
/// `repo` est le dépôt tel que la personne le nomme, pour recopier les commandes.
pub fn lift_blockers(standing: &Standing, repo: &str) -> Vec<String> {
    let mut out = Vec::new();
    let b = &standing.blocking;
    let more = |total: usize, shown: usize| match total.saturating_sub(shown) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let look = format!("`rust-anything obligations {repo} {LISTS_THEM_ALL}");
    if !b.uncovered.is_empty() {
        let cited: Vec<&str> = b
            .uncovered
            .iter()
            .take(CITED)
            .map(|u| u.id.as_str())
            .collect();
        out.push(format!(
            "{} no recorded case exercises: {} ({}{}): record a case for each, or `rust-anything obligations waive <id> --reason \"<why>\" --repo {repo}`; {look}",
            plural(b.uncovered.len(), "obligation"),
            by_family(b.uncovered.iter().map(|u| u.family)),
            cited.join(", "),
            more(b.uncovered.len(), CITED)
        ));
    }
    if !b.families.is_empty() {
        let names: Vec<&str> = b.families.iter().map(|f| f.family.label()).collect();
        let stale = b.families.iter().filter(|f| f.stale.is_some()).count();
        let why = if stale > 0 {
            format!(", {stale} with an attestation that no longer matches")
        } else {
            String::new()
        };
        out.push(format!(
            "{} the ledger cannot prove complete {}{why}: `rust-anything obligations attest {} --reason \"<why>\" --repo {repo}`; {look}",
            plural(b.families.len(), "family"),
            "and nobody attested",
            names.join(" ")
        ));
    }
    if !b.wildcards.is_empty() {
        let cited: Vec<&str> = b
            .wildcards
            .iter()
            .take(CITED)
            .map(|w| w.id.as_str())
            .collect();
        let unread = b.wildcards.iter().filter(|w| w.unread.is_some()).count();
        let tail = if unread > 0 {
            format!(" ({unread} of them could not be opened: fix the file, they cannot be waived)")
        } else {
            String::new()
        };
        out.push(format!(
            "{} in the recorded expected output hold a `...` line that matches any number of lines, or could not be read: {}{}{tail}; `rust-anything obligations waive <id> --reason \"<why>\" --repo {repo}`; {look}",
            plural(b.wildcards.len(), "file"),
            cited.join(", "),
            more(b.wildcards.len(), CITED)
        ));
    }
    if !b.fallbacks.is_empty() {
        let cited: Vec<&str> = b
            .fallbacks
            .iter()
            .take(CITED)
            .map(|f| f.id.as_str())
            .collect();
        let unreadable = if b.fallbacks.iter().any(|f| is_unreadable_kind(&f.kind)) {
            "; a `skipped` or `truncated` one cannot be recorded, only its size is known: run again with a fresh journal, or waive it"
        } else {
            ""
        };
        out.push(format!(
            "{} the front door handed back to the original that no recorded case or registry entry explains: {}{}; `rust-anything obligations fallbacks <journal> --repo {repo} --inputs <file>` then `rust-anything app record --inputs <file>`, or `rust-anything obligations waive <id> --reason \"<why>\" --repo {repo}`; {look}{unreadable}",
            plural(b.fallbacks.len(), "fallback"),
            cited.join(", "),
            more(b.fallbacks.len(), CITED)
        ));
    }
    out
}

fn is_unreadable_kind(kind: &str) -> bool {
    matches!(kind, "skipped" | "truncated")
}

fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else if noun == "family" {
        format!("{n} families")
    } else {
        format!("{n} {noun}s")
    }
}

/// `export 3, flag 1`: le compte par famille, dans l'ordre du registre.
fn by_family(families: impl Iterator<Item = Family>) -> String {
    let mut counts: BTreeMap<Family, usize> = BTreeMap::new();
    for f in families {
        *counts.entry(f).or_default() += 1;
    }
    counts
        .iter()
        .map(|(f, n)| format!("{} {n}", f.label()))
        .collect::<Vec<_>>()
        .join(", ")
}

/// L'état pour un humain: par groupe le compte par famille et les premiers éléments, la commande
/// qui débloque, puis ce qui est levé et attesté.
pub fn standing_text(s: &Standing) -> String {
    let mut out = String::new();
    let _ = render(&mut out, s);
    out
}

fn render(out: &mut String, s: &Standing) -> std::fmt::Result {
    let b = &s.blocking;
    if s.blocks() {
        writeln!(
            out,
            "Standing of the original's obligations ({}): {} block `app lift`.\n",
            s.language.name(),
            s.blocking_count()
        )?;
    } else {
        writeln!(
            out,
            "Standing of the original's obligations ({}): nothing blocks `app lift`.\n",
            s.language.name()
        )?;
    }
    if !b.uncovered.is_empty() {
        writeln!(
            out,
            "Obligations with no recorded case: {} ({})",
            b.uncovered.len(),
            by_family(b.uncovered.iter().map(|u| u.family))
        )?;
        for u in b.uncovered.iter().take(SHOWN) {
            match &u.note {
                Some(note) => writeln!(out, "  {}  {note}", u.id)?,
                None => writeln!(out, "  {}", u.id)?,
            }
            if let Some(candidate) = &u.candidate {
                writeln!(out, "      to record it: {candidate}")?;
            }
        }
        more_line(out, b.uncovered.len())?;
        writeln!(
            out,
            "  Record a case for each, or decide it is not worth one:\n    rust-anything obligations waive <id>... --reason \"<why>\"\n"
        )?;
    }
    if !b.families.is_empty() {
        writeln!(out, "Families nobody has attested: {}", b.families.len())?;
        for f in &b.families {
            let mut line = format!(
                "  {:<10}  {:<10}  {} listed, {} not listed",
                f.family.label(),
                f.state.label(),
                f.obligations,
                f.unlisted
            );
            if let Some(stale) = &f.stale {
                line.push_str(&format!(
                    "; attested under {} when it had {} listed and {} not listed ({}), so the attestation no longer holds",
                    stale.adr,
                    stale.obligations,
                    stale.unlisted,
                    stale.state.label()
                ));
            }
            writeln!(out, "{line}")?;
            if let Some(reason) = &f.reason {
                writeln!(out, "  {:<10}  {reason}", "")?;
            }
        }
        let names: Vec<&str> = b.families.iter().map(|f| f.family.label()).collect();
        writeln!(
            out,
            "  A person signs what the ledger cannot see:\n    rust-anything obligations attest {} --reason \"<why>\"\n",
            names.join(" ")
        )?;
    }
    if !b.wildcards.is_empty() {
        writeln!(
            out,
            "Expected files with a `...` line (any number of lines) or that could not be opened: {}",
            b.wildcards.len()
        )?;
        for w in b.wildcards.iter().take(SHOWN) {
            match &w.unread {
                Some(why) => writeln!(out, "  {}  not read: {why}", w.id)?,
                None => writeln!(out, "  {}  ({}, {})", w.id, w.case, w.field)?,
            }
        }
        more_line(out, b.wildcards.len())?;
        writeln!(
            out,
            "  A `...` line makes the file accept any output between its neighbours:\n    rust-anything obligations waive <id>... --reason \"<why>\"\n  A file that could not be opened is fixed, not waived.\n"
        )?;
    }
    if !b.fallbacks.is_empty() {
        writeln!(
            out,
            "Fallbacks to the original that nothing explains: {}",
            b.fallbacks.len()
        )?;
        for f in b.fallbacks.iter().take(SHOWN) {
            let status = f.status.map_or(String::new(), |s| format!(" -> {s}"));
            writeln!(out, "  {}  {}{status}", f.id, f.entry)?;
            writeln!(out, "      {}", f.why)?;
        }
        more_line(out, b.fallbacks.len())?;
        writeln!(
            out,
            "  Record each as a case, then record it:
    rust-anything obligations fallbacks <journal>... --inputs <file>
    rust-anything app record --inputs <file>
  or decide it is not worth one:
    rust-anything obligations waive <id>... --reason \"<why>\"
"
        )?;
        if b.fallbacks.iter().any(|f| is_unreadable_kind(&f.kind)) {
            writeln!(
                out,
                "  A `skipped` or `truncated` one has only a size to go by, so it cannot be recorded:
    run again with a fresh journal, or waive it
"
            )?;
        }
    }
    if !s.waived.is_empty() {
        writeln!(out, "Waived: {}", s.waived.len())?;
        for w in s.waived.iter().take(SHOWN) {
            writeln!(out, "  {}  {}  {}", w.id, w.adr, w.reason)?;
        }
        more_line(out, s.waived.len())?;
    }
    if !s.attested.is_empty() {
        writeln!(out, "Attested: {}", s.attested.len())?;
        for a in &s.attested {
            writeln!(
                out,
                "  {:<10}  {}  {} listed, {} not listed ({})",
                a.family.label(),
                a.adr,
                a.obligations,
                a.unlisted,
                a.state.label()
            )?;
        }
    }
    if !s.notes.is_empty() {
        writeln!(out, "\nNotes:")?;
        for note in s.notes.iter().take(SHOWN) {
            writeln!(out, "  {note}")?;
        }
        more_line(out, s.notes.len())?;
    }
    Ok(())
}

fn more_line(out: &mut String, total: usize) -> std::fmt::Result {
    if total > SHOWN {
        writeln!(out, "  ... and {} more (see --json)", total - SHOWN)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_hash_is_fnv_1a_of_the_bytes() {
        // Les vecteurs de test publiés de FNV-1a, 64 bits.
        assert_eq!(fnv16(b""), "cbf29ce484222325");
        assert_eq!(fnv16(b"a"), "af63dc4c8601ec8c");
        assert_eq!(fnv16(b"foobar"), "85944171f73967e8");
    }

    fn sample() -> Standing {
        Standing {
            schema: STANDING_SCHEMA.to_string(),
            language: Lang::Ts,
            blocking: Blocking {
                uncovered: vec![
                    Uncovered {
                        id: "export:a.ts#f".into(),
                        family: Family::Export,
                        note: Some("no case calls it".into()),
                        candidate: Some("{\"fn\":\"f\"}".into()),
                    },
                    Uncovered {
                        id: "flag:a.ts#run/--x".into(),
                        family: Family::Flag,
                        note: None,
                        candidate: None,
                    },
                ],
                families: vec![UnattestedFamily {
                    family: Family::Command,
                    state: Completeness::Enumerated,
                    obligations: 6,
                    unlisted: 0,
                    reason: None,
                    stale: Some(StaleAttestation {
                        adr: "ADR-004".into(),
                        state: Completeness::Enumerated,
                        obligations: 5,
                        unlisted: 0,
                    }),
                }],
                wildcards: vec![WildcardItem {
                    id: "wildcard:unread:rust/app-cases/a.stdout".into(),
                    case: "cli:a".into(),
                    field: "stdout".into(),
                    unread: Some("a link that leaves the repository".into()),
                }],
                fallbacks: vec![FallbackItem {
                    id: "fallback:cli#af63dc4c8601ec8c".into(),
                    kind: "cli".into(),
                    entry: "build --out d".into(),
                    status: Some(0),
                    why: "no command `build` is declared".into(),
                }],
            },
            waived: Vec::new(),
            attested: Vec::new(),
            notes: Vec::new(),
        }
    }

    #[test]
    fn the_text_names_each_group_and_the_command_that_unblocks_it() {
        let text = standing_text(&sample());
        assert!(text.contains("5 block `app lift`"), "{text}");
        assert!(
            text.contains("Obligations with no recorded case: 2 (export 1, flag 1)"),
            "{text}"
        );
        assert!(text.contains("to record it: {\"fn\":\"f\"}"), "{text}");
        assert!(
            text.contains("rust-anything obligations waive <id>... --reason \"<why>\""),
            "{text}"
        );
        assert!(
            text.contains("attested under ADR-004 when it had 5 listed"),
            "{text}"
        );
        assert!(
            text.contains("rust-anything obligations attest command --reason \"<why>\""),
            "{text}"
        );
        assert!(
            text.contains("not read: a link that leaves the repository"),
            "{text}"
        );
        assert!(
            text.contains("A file that could not be opened is fixed, not waived."),
            "{text}"
        );
    }

    #[test]
    fn the_lift_blockers_are_one_line_per_group_with_the_unblocking_command() {
        let lines = lift_blockers(&sample(), "app");
        assert_eq!(lines.len(), 4, "{lines:?}");
        assert!(lines[0].starts_with("2 obligations no recorded case exercises: export 1, flag 1 (export:a.ts#f, flag:a.ts#run/--x)"), "{}", lines[0]);
        assert!(
            lines[0].contains("rust-anything obligations waive <id> --reason \"<why>\" --repo app")
        );
        assert!(
            lines[1]
                .contains("rust-anything obligations attest command --reason \"<why>\" --repo app")
        );
        assert!(lines[1].contains("1 with an attestation that no longer matches"));
        assert!(
            lines[2].contains("1 of them could not be opened: fix the file, they cannot be waived")
        );
        assert!(
            lines[3].starts_with("1 fallback the front door handed back to the original that no recorded case or registry entry explains: fallback:cli#af63dc4c8601ec8c"),
            "{}",
            lines[3]
        );
        assert!(
            lines[3].contains(
                "rust-anything obligations fallbacks <journal> --repo app --inputs <file>"
            )
        );
        assert!(lines[3].contains("rust-anything app record --inputs <file>"));
        assert!(
            lines[3].contains("rust-anything obligations waive <id> --reason \"<why>\" --repo app")
        );
        for line in &lines {
            assert!(
                line.ends_with("`rust-anything obligations app --check` lists them all"),
                "{line}"
            );
        }
    }

    #[test]
    fn a_long_list_is_cut_and_says_how_many_are_left() {
        let mut s = sample();
        s.blocking.uncovered = (0..60)
            .map(|i| Uncovered {
                id: format!("export:a.ts#f{i:02}"),
                family: Family::Export,
                note: None,
                candidate: None,
            })
            .collect();
        let text = standing_text(&s);
        assert!(text.contains("... and 10 more (see --json)"), "{text}");
        assert!(text.contains("export:a.ts#f49"));
        assert!(!text.contains("export:a.ts#f50"));
        let lines = lift_blockers(&s, ".");
        assert!(lines[0].contains("and 50 more"), "{}", lines[0]);
    }

    #[test]
    fn nothing_blocking_says_so() {
        let mut s = sample();
        s.blocking = Blocking::default();
        assert!(!s.blocks());
        assert!(standing_text(&s).contains("nothing blocks `app lift`"));
        assert!(lift_blockers(&s, ".").is_empty());
    }
}
