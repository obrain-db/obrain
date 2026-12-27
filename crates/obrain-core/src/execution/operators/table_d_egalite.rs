//! Les nœuds d'un motif, rangés le temps d'une requête par la valeur de quelques propriétés.
//!
//! C'est l'index que le magasin n'a pas. Le sien lit toute la base et sert à toutes les requêtes ;
//! celui-ci ne lit que l'étiquette du motif, une fois, au lieu d'une fois par ligne externe
//! (obrain#189 : `EXISTS { MATCH (a:Alert) WHERE a.id = x.alerte }`).

use arcstr::ArcStr;
use obrain_common::types::{NodeId, Value, value_cmp};
use obrain_common::utils::hash::FxHashMap;
use smallvec::SmallVec;

/// Une valeur, telle que deux valeurs égales pour `=` ont la même clé.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum Cle {
    Booleen(bool),
    /// Un entier, ou le flottant qui lui est exactement égal.
    Entier(i64),
    /// L'instant d'une chaîne datetime, quelle que soit son écriture.
    Instant(i128),
    Texte(ArcStr),
}

impl Cle {
    /// `None` : cette valeur n'égale aucune de celles qui ont une clé.
    fn de(valeur: &Value) -> Option<Self> {
        match valeur {
            Value::Bool(b) => Some(Self::Booleen(*b)),
            Value::Int64(i) => Some(Self::Entier(*i)),
            Value::Float64(f) => value_cmp::entier_egal_au_flottant(*f).map(Self::Entier),
            Value::String(s) => Some(match value_cmp::instant_de_chaine(s) {
                Some(instant) => Self::Instant(instant),
                None => Self::Texte(s.clone()),
            }),
            _ => None,
        }
    }
}

type Cles = SmallVec<[Cle; 2]>;

/// Voir l'en-tête du module.
#[derive(Default)]
pub(super) struct TableDEgalite {
    rangees: FxHashMap<Cles, Vec<NodeId>>,
    /// Les nœuds dont une valeur n'a pas de clé (flottant non entier, date, liste…), avec elles.
    /// Peu nombreux d'ordinaire, ils se comparent un par un.
    autres: Vec<(NodeId, Vec<Value>)>,
}

impl TableDEgalite {
    /// Range `noeud` sous `valeurs`, une par propriété. Une valeur absente ou nulle n'égale rien.
    pub(super) fn ranger(&mut self, noeud: NodeId, valeurs: Vec<Option<Value>>) {
        let Some(valeurs) = (valeurs.into_iter())
            .map(|valeur| valeur.filter(|v| !matches!(v, Value::Null)))
            .collect::<Option<Vec<Value>>>()
        else {
            return;
        };
        match valeurs.iter().map(Cle::de).collect::<Option<Cles>>() {
            Some(cles) => self.rangees.entry(cles).or_default().push(noeud),
            None => self.autres.push((noeud, valeurs)),
        }
    }

    /// Les nœuds dont chaque valeur égale celle de `valeurs`, au sens de `=`.
    pub(super) fn chercher(&self, valeurs: &[Value]) -> Vec<NodeId> {
        match valeurs.iter().map(Cle::de).collect::<Option<Cles>>() {
            Some(cles) => self.rangees.get(&cles).cloned().unwrap_or_default(),
            None => (self.autres.iter())
                .filter(|(_, siennes)| {
                    (siennes.iter().zip(valeurs))
                        .all(|(a, b)| value_cmp::egaler(a, b) == Some(true))
                })
                .map(|(noeud, _)| *noeud)
                .collect(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// La table rend, pour toute valeur, ce que rendrait `=` sur chacune.
    #[test]
    fn la_table_dit_ce_que_dit_l_egalite() {
        let valeurs = [
            Value::Null,
            Value::Bool(true),
            Value::Int64(0),
            Value::Int64(1),
            Value::Int64(i64::MAX),
            Value::Float64(-0.0),
            Value::Float64(1.0),
            Value::Float64(1.5),
            Value::Float64(f64::NAN),
            Value::Float64(f64::INFINITY),
            Value::Float64(9_223_372_036_854_775_807.0),
            Value::from("1"),
            Value::from("x".repeat(400).as_str()),
            Value::from("2026-01-01T10:00:00Z"),
            Value::from("2026-01-01T12:00:00+02:00"),
            Value::from("2026-01-01"),
            Value::List(vec![Value::Int64(1)].into()),
            Value::List(vec![Value::Float64(1.0)].into()),
            Value::List(vec![Value::Null].into()),
        ];
        let mut une = TableDEgalite::default();
        let mut deux = TableDEgalite::default();
        let mut rang = 0;
        for a in &valeurs {
            une.ranger(NodeId::new(rang), vec![Some(a.clone())]);
            for b in &valeurs {
                deux.ranger(NodeId::new(rang), vec![Some(a.clone()), Some(b.clone())]);
                rang += 1;
            }
        }
        une.ranger(NodeId::new(9_999), vec![None]);
        let n = valeurs.len() as u64;
        let egal = |a: &Value, b: &Value| value_cmp::egaler(a, b) == Some(true);
        for x in valeurs.iter().filter(|x| !matches!(x, Value::Null)) {
            let attendus: Vec<NodeId> = (0..n)
                .filter(|a| egal(&valeurs[*a as usize], x))
                .map(|a| NodeId::new(a * n))
                .collect();
            assert_eq!(une.chercher(std::slice::from_ref(x)), attendus, "{x:?}");
            for y in valeurs.iter().filter(|y| !matches!(y, Value::Null)) {
                let attendus: Vec<NodeId> = (0..n * n)
                    .filter(|r| {
                        let (a, b) = (&valeurs[(r / n) as usize], &valeurs[(r % n) as usize]);
                        egal(a, x) && egal(b, y)
                    })
                    .map(NodeId::new)
                    .collect();
                assert_eq!(
                    deux.chercher(&[x.clone(), y.clone()]),
                    attendus,
                    "{x:?} {y:?}"
                );
            }
        }
    }
}
