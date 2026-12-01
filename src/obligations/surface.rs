//! Ce qu'un fichier source déclare de la surface de l'original: le type que rendent les
//! détecteurs de chaque langage.

use std::collections::BTreeSet;

use super::Family;

/// La surface déclarée par un fichier. Seules les familles `Command`, `Flag`, `Route` et `Env`
/// viennent d'ici: les exports et les chemins d'erreur sortent des analyses existantes.
#[derive(Debug, Default)]
pub struct Surface {
    /// Les éléments énumérés.
    pub found: Vec<Found>,
    /// Les endroits où la surface existe sans pouvoir être énumérée: site dynamique ou non
    /// littéral, ou surface sans détecteur (`argv` brut, analyseur ou framework inconnu).
    pub unresolved: Vec<UnresolvedInFile>,
    /// Les détecteurs qui ont reconnu quelque chose, par exemple `(Command, "commander")` ou
    /// `(Route, "express")`.
    pub recognised: BTreeSet<(Family, String)>,
    /// Les paquets externes que le fichier importe et que le détecteur ne sait pas classer, avec
    /// la ligne de l'import: ni module intégré au langage, ni bibliothèque que le détecteur lit ou
    /// signale déjà, ni paquet connu pour ne rien déclarer. Un tel paquet peut déclarer des
    /// commandes, des drapeaux ou des routes, ou lire l'environnement: le registre en fait un site.
    pub unknown_packages: Vec<(String, u32)>,
}

/// Un élément de surface trouvé dans un fichier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub family: Family,
    /// Le nom tel qu'il entre dans l'identifiant: la commande, le drapeau (`--out`), la variable
    /// d'environnement, ou pour une route `METHODE chemin` (`GET /users/:id`).
    pub name: String,
    pub line: u32,
    /// La commande propriétaire d'un drapeau; `None` pour un drapeau global.
    pub scope: Option<String>,
    /// Précision libre: alias d'un drapeau, gestionnaire d'une route, valeur par défaut.
    pub detail: Option<String>,
}

/// Un site de surface qu'un détecteur n'a pas pu énumérer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnresolvedInFile {
    pub family: Family,
    pub line: u32,
    pub reason: String,
}
