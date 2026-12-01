//! Ce que le registre et les cas enregistrés disent d'une ligne du journal des fallbacks
//! (`obligations fallbacks`).
//!
//! Rien n'est réécrit ici: `explains` des deux index appelle les règles qui lient un cas
//! (`read_case`, `place`), et les candidats se calculent avec ces mêmes index, auxquels on ajoute
//! les lignes expliquées comme des cas en mémoire. Les fichiers qu'on ouvre (le `.stdin` d'un cas)
//! passent par `open_bytes`, la garde des autres lectures, et seulement quand les arguments sont
//! déjà égaux.
//!
//! Tout est écrit refus d'abord: un fichier refusé, un stdin qu'on ne sait pas lire ou une ligne
//! que le journal marque `lossy` n'enregistrent rien et n'expliquent rien.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::app::{CASES_DIR, RecordedCase, RecordedStatus, RecordedStdin};
use crate::http::{RecordedBody, RecordedRequest};
use crate::obligations::standing::fnv16;
use crate::obligations::{Family, Ledger, Obligation};
use crate::walk::Canonical;

use super::{OpenedBytes, Sources, cli, env, open_bytes, routes};

/// La longueur et l'empreinte FNV-1a d'un stdin ou d'un corps, telles que le journal les écrit.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Digest {
    pub bytes: u64,
    pub fnv: String,
}

impl Digest {
    fn of(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.len() as u64,
            fnv: fnv16(bytes),
        }
    }
}

/// Le corps d'un cas enregistré est-il celui d'un repli (`None`: le repli n'en avait pas)? Un corps
/// vide vaut aucun corps; un corps que le haut du cas ne donne pas (`Unread`) n'est celui d'aucun
/// repli, ni « sans corps » ni autre chose.
fn same_body(sent: &RecordedBody, want: Option<&Digest>) -> bool {
    match (sent, want) {
        (RecordedBody::None, None) => true,
        (RecordedBody::Bytes(bytes), None) => bytes.is_empty(),
        (RecordedBody::Bytes(bytes), Some(want)) => !bytes.is_empty() && &Digest::of(bytes) == want,
        (RecordedBody::None, Some(_)) | (RecordedBody::Unread, _) => false,
    }
}

/// Une ligne de commande expliquée par le registre: son nom en mémoire et ses arguments.
pub(crate) struct CliProbe {
    pub name: String,
    pub args: Vec<String>,
}

/// Une requête expliquée par le registre: son nom en mémoire, sa méthode et sa cible.
pub(crate) struct HttpProbe {
    pub name: String,
    pub method: String,
    pub target: String,
}

pub(crate) struct Lens {
    root: PathBuf,
    sources: Sources,
    cli: cli::Index,
    http: routes::Index,
}

impl Lens {
    /// Lit les cas du dépôt `root` et prépare les règles du registre `ledger`.
    pub fn load(root: &Path, ledger: &Ledger) -> Result<Self> {
        let root = root
            .canonical()
            .with_context(|| format!("finding {}", root.display()))?;
        let sources = Sources::read(&root)?;
        let cli = cli::Index::new(ledger, &sources.cli);
        let http = routes::Index::new(ledger, &sources.http, sources.config.as_ref());
        Ok(Self {
            root,
            sources,
            cli,
            http,
        })
    }

    /// Un cas de CLI enregistré a-t-il exactement ces arguments, une sortie 0 et, si la ligne du
    /// journal porte un stdin, un stdin de même longueur et de même empreinte? Sans stdin dans la
    /// ligne (l'original a hérité du terminal), les arguments suffisent.
    /// Un cas qui ajoute des variables d'environnement n'enregistre rien: l'environnement du repli
    /// n'est pas dans le journal, et le même argument pourrait faire autre chose.
    pub fn cli_recorded(&self, args: &[String], stdin: Option<&Digest>) -> bool {
        self.sources.cli.iter().any(|case| {
            case.status == RecordedStatus::Code(0)
                && case.env_add.is_empty()
                && case.args == args
                && stdin.is_none_or(|want| self.case_stdin(case).is_some_and(|got| &got == want))
        })
    }

    /// Le stdin d'un cas, `None` si on ne sait pas le lire (fichier refusé): il n'enregistre alors
    /// rien. Un cas sans stdin envoie un stdin vide, comme `replay`.
    fn case_stdin(&self, case: &RecordedCase) -> Option<Digest> {
        match &case.stdin {
            RecordedStdin::Inline(text) => Some(Digest::of(text.as_bytes())),
            RecordedStdin::File(file) => {
                match open_bytes(&self.root, &format!("{CASES_DIR}/{file}")) {
                    OpenedBytes::Absent => Some(Digest::of(b"")),
                    OpenedBytes::Bytes(bytes) => Some(Digest::of(&bytes)),
                    OpenedBytes::Refused(_) => None,
                }
            }
        }
    }

    /// Un cas HTTP enregistré a-t-il la même méthode, le même chemin (requête comprise), une
    /// réponse 2xx et le même corps (aucun corps ↔ aucune empreinte)?
    pub fn http_recorded(&self, method: &str, target: &str, body: Option<&Digest>) -> bool {
        self.sources.http.iter().any(|case| {
            (200..300).contains(&case.status)
                && case.method == method
                && case.full_path == target
                && same_body(&case.body, body)
        })
    }

    /// Le registre explique-t-il cette ligne de commande?
    pub fn cli_explained(&self, args: &[String]) -> Result<(), String> {
        self.cli.explains(args)
    }

    /// Le registre explique-t-il cette requête? `Ok(route)`.
    pub fn http_explained(&self, method: &str, target: &str) -> Result<String, String> {
        self.http.explains(method, target)
    }

    /// Pour chaque ligne, les obligations sans cas qu'un cas de cette ligne ferait passer à `matched`.
    /// `uncovered` sont les identifiants des obligations qui n'ont aucun cas aujourd'hui; les index
    /// sont ceux des règles, avec les lignes en plus comme des cas de CLI qui sortent en 0 et des
    /// requêtes qui répondent 200. Une ligne qui n'en fait passer aucune n'est pas dans le résultat.
    pub fn gains(
        &self,
        ledger: &Ledger,
        uncovered: &BTreeSet<String>,
        clis: &[CliProbe],
        https: &[HttpProbe],
    ) -> BTreeMap<String, Vec<String>> {
        let mut cases: Vec<RecordedCase> = self.sources.cli.clone();
        cases.extend(clis.iter().map(|p| RecordedCase {
            name: p.name.clone(),
            args: p.args.clone(),
            env_add: BTreeMap::new(),
            status: RecordedStatus::Code(0),
            stdin: RecordedStdin::Inline(String::new()),
        }));
        let mut requests: Vec<RecordedRequest> = self.sources.http.clone();
        requests.extend(https.iter().map(|p| {
            RecordedRequest {
                name: p.name.clone(),
                method: p.method.clone(),
                path: p
                    .target
                    .split(['?', '#'])
                    .next()
                    .unwrap_or_default()
                    .to_string(),
                full_path: p.target.clone(),
                body: RecordedBody::None,
                status: 200,
            }
        }));
        let cli = cli::Index::new(ledger, &cases);
        let http = routes::Index::new(ledger, &requests, self.sources.config.as_ref());
        let names: BTreeSet<String> = clis
            .iter()
            .map(|p| format!("cli:{}", p.name))
            .chain(https.iter().map(|p| format!("http:{}", p.name)))
            .collect();
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for o in ledger
            .obligations
            .iter()
            .filter(|o| uncovered.contains(&o.id))
        {
            let verdict = verdict(&cli, &http, o);
            let Some(verdict) = verdict else { continue };
            for case in verdict.iter().filter(|c| names.contains(*c)) {
                let name = case.split_once(':').map_or(case.as_str(), |(_, n)| n);
                out.entry(name.to_string()).or_default().push(o.id.clone());
            }
        }
        out
    }
}

/// Les références de cas que les règles de `o` lient, ou `None` si `o` n'est liée par aucune. Seules
/// les familles qu'un cas de CLI ou HTTP lie sont regardées: les unités ne bougent pas.
fn verdict(cli: &cli::Index, http: &routes::Index, o: &Obligation) -> Option<BTreeSet<String>> {
    let verdict = match o.family {
        Family::Command => cli.command(o),
        Family::Flag => cli.flag(o),
        Family::Route => http.route(o),
        Family::Env => env(cli, http, o),
        Family::Export | Family::ErrorPath => return None,
    };
    (verdict.rule.is_some() && !verdict.cases.is_empty()).then_some(verdict.cases)
}
