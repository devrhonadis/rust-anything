//! Combien de fois chaque nom est lié dans le fichier (déclaration, paramètre, `catch`, import,
//! nom de fonction ou de classe), et quels noms sont des paramètres.
//!
//! On ne suit pas les portées: un nom lié une seule fois désigne la même chose partout, donc son
//! origine est prouvée; un nom lié plusieurs fois peut désigner autre chose selon l'endroit, donc
//! son origine est inconnue.

use std::collections::{HashMap, HashSet};

use oxc_ast::ast::{BindingIdentifier, FormalParameter, FormalParameterRest, Program};
use oxc_ast_visit::{Visit, walk};

#[derive(Default)]
pub(super) struct Bindings {
    counts: HashMap<String, u32>,
    /// Les noms liés par un paramètre de fonction: leur valeur vient de l'appelant.
    params: HashSet<String>,
    /// Profondeur dans un paramètre (les noms d'un motif `{ a, b }` en sont aussi).
    in_param: u32,
}

impl Bindings {
    pub(super) fn read(program: &Program<'_>) -> Self {
        let mut reader = Self::default();
        reader.visit_program(program);
        reader
    }

    /// Le nom est-il lié plus d'une fois dans le fichier?
    pub(super) fn is_ambiguous(&self, name: &str) -> bool {
        self.counts.get(name).is_some_and(|n| *n > 1)
    }

    /// Combien de fois le nom est lié dans le fichier.
    pub(super) fn count(&self, name: &str) -> u32 {
        self.counts.get(name).copied().unwrap_or(0)
    }

    /// Le nom est-il lié au moins une fois dans le fichier?
    pub(super) fn is_bound(&self, name: &str) -> bool {
        self.counts.contains_key(name)
    }

    /// Le nom est-il (au moins une fois) un paramètre de fonction?
    pub(super) fn is_param(&self, name: &str) -> bool {
        self.params.contains(name)
    }
}

impl<'a> Visit<'a> for Bindings {
    fn visit_binding_identifier(&mut self, it: &BindingIdentifier<'a>) {
        let name = it.name.as_str().to_string();
        if self.in_param > 0 {
            self.params.insert(name.clone());
        }
        *self.counts.entry(name).or_insert(0) += 1;
        walk::walk_binding_identifier(self, it);
    }

    fn visit_formal_parameter(&mut self, it: &FormalParameter<'a>) {
        self.in_param += 1;
        walk::walk_formal_parameter(self, it);
        self.in_param -= 1;
    }

    fn visit_formal_parameter_rest(&mut self, it: &FormalParameterRest<'a>) {
        self.in_param += 1;
        walk::walk_formal_parameter_rest(self, it);
        self.in_param -= 1;
    }
}
