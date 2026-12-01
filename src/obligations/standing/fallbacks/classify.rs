//! Ce que chaque entrée du journal devient: refusée par l'original, déjà enregistrée, expliquée
//! par le registre, ou hors du registre. Le refus d'abord: une entrée n'est « enregistrée » ou
//! « expliquée » que si la règle qui lie les cas (`Lens`, donc `read_case` et `place`) le dit, et
//! dans le doute (une règle qui refuse, un site non lu, un registre `unknown`) elle est dehors.

use std::collections::BTreeSet;

use serde::Serialize;

use super::entry::{Entry, Identity};
use crate::obligations::Ledger;
use crate::obligations::evidence::{CliProbe, HttpProbe, Lens};

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "class", rename_all = "kebab-case")]
pub(crate) enum Class {
    /// L'original l'a refusée (sortie non nulle, réponse hors 2xx ou absente): elle ne dit rien de
    /// ce que le programme doit faire.
    Refused,
    /// Un cas enregistré a la même entrée.
    Recorded,
    /// Le registre la lit: une commande ou une route que l'original déclare. `gains` sont les
    /// obligations sans cas qu'un cas de cette entrée ferait passer à `matched`.
    Explained { by: String, gains: Vec<String> },
    /// Ni enregistrée ni expliquée: servie par l'original, que rien de ce qu'on a lu ne couvre.
    Outside { why: String },
}

/// Une entrée du journal et ce qu'on en a conclu.
#[derive(Clone, Debug)]
pub(crate) struct Judged {
    pub id: String,
    pub entry: Entry,
    pub class: Class,
}

impl Judged {
    /// Bloque-t-elle, tant qu'aucune levée ne la couvre? Seule une entrée hors du registre bloque.
    pub fn blocks(&self) -> bool {
        matches!(self.class, Class::Outside { .. })
    }

    /// Le nom du cas que `--inputs` lui donne.
    pub fn case_name(&self) -> String {
        format!("fallback-{}", self.entry.digest())
    }
}

/// Juge chaque entrée. `journal` dit d'où elles viennent: celles d'un journal que l'original a
/// refusées sont comptées sans bloquer; celles du fichier rangé (`stored`) ne passent pas par ce
/// refus, parce qu'une main a pu y écrire n'importe quel statut et qu'on ne lève pas à la place de
/// la personne. `uncovered` sont les obligations sans cas, pour calculer ce qu'un cas gagnerait.
pub(crate) fn judge(
    lens: &Lens,
    ledger: &Ledger,
    uncovered: &BTreeSet<String>,
    entries: Vec<Entry>,
    journal: bool,
) -> Vec<Judged> {
    let mut out: Vec<Judged> = entries
        .into_iter()
        .map(|entry| Judged {
            id: entry.id(),
            class: class_of(lens, &entry, journal),
            entry,
        })
        .collect();
    let mut clis = Vec::new();
    let mut https = Vec::new();
    for j in &out {
        if !matches!(j.class, Class::Explained { .. }) {
            continue;
        }
        let name = j.case_name();
        match &j.entry.identity {
            Identity::Cli { args, .. } => clis.push(CliProbe {
                name,
                args: args.clone(),
            }),
            Identity::Http { method, path, .. } => https.push(HttpProbe {
                name,
                method: method.clone(),
                target: path.clone(),
            }),
            // Jamais expliquées (voir `class_of`): rien à sonder.
            Identity::Skipped { .. } | Identity::Truncated { .. } => {}
        }
    }
    if uncovered.is_empty() || (clis.is_empty() && https.is_empty()) {
        return out;
    }
    let gained = lens.gains(ledger, uncovered, &clis, &https);
    for j in &mut out {
        let name = j.case_name();
        if let Class::Explained { gains, .. } = &mut j.class
            && let Some(found) = gained.get(&name)
        {
            let mut found = found.clone();
            found.sort();
            found.dedup();
            *gains = found;
        }
    }
    out
}

fn class_of(lens: &Lens, entry: &Entry, journal: bool) -> Class {
    // Ce dont on ne sait que la taille n'est ni refusé par l'original (on ne sait pas ce qu'il a
    // répondu), ni enregistré, ni expliqué: dehors, et seule une levée le couvre.
    match &entry.identity {
        Identity::Skipped { bytes, .. } => {
            return Class::Outside {
                why: format!(
                    "a fallback of {bytes} bytes was too long to be journaled: nothing is known of it but its size; run again with a fresh journal, or waive it"
                ),
            };
        }
        Identity::Truncated { bytes, .. } => {
            return Class::Outside {
                why: format!(
                    "the journal reached its bound after {bytes} bytes: later fallbacks were not written; run again with a fresh journal, or waive it"
                ),
            };
        }
        _ => {}
    }
    if journal && !entry.served() {
        return Class::Refused;
    }
    match &entry.identity {
        Identity::Cli { lossy: true, .. } => Class::Outside {
            why: "an argument is not UTF-8: the line shown is not the line that ran, so no case can be matched to it or recorded from it".to_string(),
        },
        Identity::Cli { args, stdin, .. } => {
            if lens.cli_recorded(args, stdin.as_ref()) {
                return Class::Recorded;
            }
            match lens.cli_explained(args) {
                Ok(()) => Class::Explained {
                    by: "a command line the registry reads".to_string(),
                    gains: Vec::new(),
                },
                Err(why) => Class::Outside { why },
            }
        }
        Identity::Http { method, path, body } => {
            if lens.http_recorded(method, path, body.as_ref()) {
                return Class::Recorded;
            }
            match lens.http_explained(method, path) {
                Ok(route) => Class::Explained {
                    by: format!("route {route}"),
                    gains: Vec::new(),
                },
                Err(why) => Class::Outside { why },
            }
        }
        Identity::Skipped { .. } | Identity::Truncated { .. } => Class::Outside {
            why: "nothing is known of it".to_string(),
        },
    }
}
