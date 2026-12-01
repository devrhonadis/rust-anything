//! Ce que la lecture d'un fichier source rend au registre, quel que soit le langage.

/// Un nom exporté par un fichier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Named {
    pub name: String,
    pub line: u32,
    /// Le genre de chose exportée: `value`, `enum`, `re-export`, `static method`...
    pub detail: Option<String>,
}

impl Named {
    pub fn new(name: impl Into<String>, line: u32, detail: Option<&str>) -> Self {
        Self {
            name: name.into(),
            line,
            detail: detail.map(str::to_string),
        }
    }
}

/// Une instruction qui lève une erreur, avec la fonction qui la contient.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Raise {
    /// La fonction nommée la plus proche (`Classe.méthode`), ou `(module)` au niveau du fichier.
    pub owner: String,
    pub line: u32,
    /// Le texte exact de l'instruction, espaces réduits à un seul.
    pub statement: String,
}

#[derive(Debug, Default)]
pub(super) struct FileFacts {
    pub parse_errors: usize,
    pub named: Vec<Named>,
    /// Ce qui est exporté sans pouvoir être nommé: (ligne, raison).
    pub unresolved: Vec<(u32, String)>,
    /// Ré-exports relatifs sans renommage: le registre vérifie que la cible est inventoriée.
    pub relative_reexports: Vec<(u32, String)>,
    /// Ce que le fichier cache à toutes les familles sans le nommer: un imbriquement trop profond,
    /// un import relatif dont le spécificateur n'est pas un littéral: (ligne, raison).
    pub unreadable: Vec<(u32, String)>,
    /// Les sites de levée d'erreur de tout le fichier; vide pour les langages sans lecture AST.
    pub raises: Vec<Raise>,
}

/// Profondeur au-delà de laquelle un arbre n'est plus lu: le nœud devient un site non énuméré.
pub(super) const MAX_DEPTH: usize = 256;

/// La pile réservée à la lecture d'un fichier: le parseur et les visites descendent une chaîne de
/// `a.b.c` ou de `f().g()` un niveau par appel, et un niveau tient au plus quelques centaines
/// d'octets pour un octet de source. On la proportionne donc à la taille du fichier.
const STACK_PER_SOURCE_BYTE: usize = 16384;
const MIN_STACK: usize = 8 * 1024 * 1024;
const MAX_STACK: usize = 512 * 1024 * 1024;

/// `work` sur un fil dont la pile est proportionnée à `source`: une chaîne de dizaines de milliers
/// de maillons ne doit pas faire déborder la pile du fil appelant. Une panique du fil remonte telle
/// quelle; si le fil ne peut pas être créé, `work` tourne sur le fil courant.
pub(super) fn on_stack_for<T: Send>(source: &str, work: &(dyn Fn() -> T + Sync)) -> T {
    on_stack_of(source.len(), work)
}

/// Comme `on_stack_for`, pour un travail qui lit des fichiers dont le plus gros fait `bytes`.
pub(super) fn on_stack_of<T: Send>(bytes: usize, work: &(dyn Fn() -> T + Sync)) -> T {
    let stack = bytes
        .saturating_mul(STACK_PER_SOURCE_BYTE)
        .clamp(MIN_STACK, MAX_STACK);
    std::thread::scope(|scope| {
        match std::thread::Builder::new()
            .stack_size(stack)
            .spawn_scoped(scope, work)
        {
            Ok(handle) => handle
                .join()
                .unwrap_or_else(|panic| std::panic::resume_unwind(panic)),
            Err(_) => work(),
        }
    })
}

/// Espaces (retours à la ligne compris) réduits à un seul.
pub(super) fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Un seul `Named` par nom: la dernière affectation l'emporte (un export CommonJS réaffecté), à la
/// place qu'occupait sa première apparition.
pub(super) fn dedupe_last(named: Vec<Named>) -> Vec<Named> {
    let mut out: Vec<Named> = Vec::new();
    for n in named {
        match out.iter().position(|o| o.name == n.name) {
            Some(i) => out[i] = n,
            None => out.push(n),
        }
    }
    out
}

/// Numéros de ligne (à partir de 1) des positions d'un texte.
pub(super) struct Lines(Vec<u32>);

impl Lines {
    pub fn new(source: &str) -> Self {
        Self(
            std::iter::once(0)
                .chain(
                    source
                        .match_indices('\n')
                        .map(|(i, _)| u32::try_from(i + 1).unwrap_or(u32::MAX)),
                )
                .collect(),
        )
    }

    pub fn at(&self, offset: u32) -> u32 {
        u32::try_from(self.0.partition_point(|&s| s <= offset)).unwrap_or(u32::MAX)
    }
}

/// Un chemin sans `.` ni `..`, séparateurs `/`; `None` quand il sortirait de la racine.
pub(super) fn normalize(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_assignment_of_a_name_wins() {
        let out = dedupe_last(vec![
            Named::new("f", 1, None),
            Named::new("g", 2, None),
            Named::new("f", 9, Some("commonjs")),
        ]);
        let seen: Vec<(&str, u32)> = out.iter().map(|n| (n.name.as_str(), n.line)).collect();
        assert_eq!(seen, [("f", 9), ("g", 2)]);
    }

    #[test]
    fn paths_are_normalized_and_cannot_leave_the_root() {
        assert_eq!(normalize("a/./b/../c.ts").as_deref(), Some("a/c.ts"));
        assert_eq!(normalize("../x"), None);
        assert_eq!(Lines::new("a\nb\nc").at(2), 2);
    }
}
