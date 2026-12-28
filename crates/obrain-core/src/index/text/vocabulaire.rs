//! Les mots d'un index de texte, chacun avec son numéro.
//!
//! Les mots sont l'un derrière l'autre dans une seule chaîne : ni allocation, ni pointeur par
//! mot. Une table les trouve ; une autre les range par leurs deux premières lettres, pour ceux qui
//! commencent comme un mot que l'on est en train d'écrire, ou qui s'en écartent d'une faute.

use std::collections::BTreeMap;

use hashbrown::HashTable;
use obrain_common::utils::hash::hash_one;

/// Les deux premières lettres d'un mot. Il peut n'en avoir qu'une.
type Debut = (char, Option<char>);

#[derive(Default)]
pub(super) struct Vocabulaire {
    texte: String,
    /// Où finit chaque mot dans `texte`.
    fins: Vec<usize>,
    table: HashTable<u32>,
    par_debut: BTreeMap<Debut, Vec<u32>>,
}

fn debut(mot: &str) -> Option<Debut> {
    let mut lettres = mot.chars();
    Some((lettres.next()?, lettres.next()))
}

impl Vocabulaire {
    pub fn mot(&self, numero: u32) -> &str {
        let i = numero as usize;
        let debut = if i == 0 { 0 } else { self.fins[i - 1] };
        &self.texte[debut..self.fins[i]]
    }

    pub fn trouver(&self, mot: &str) -> Option<u32> {
        let trouve = |n: &u32| self.mot(*n) == mot;
        self.table.find(hash_one(&mot), trouve).copied()
    }

    /// Le numéro de `mot`, donné maintenant s'il n'en avait pas : combien il y en avait.
    pub fn donner(&mut self, mot: &str) -> u32 {
        if let Some(numero) = self.trouver(mot) {
            return numero;
        }
        let numero = self.fins.len() as u32;
        self.texte.push_str(mot);
        self.fins.push(self.texte.len());
        let (texte, fins) = (&self.texte, &self.fins);
        let empreinte = |n: &u32| {
            let i = *n as usize;
            let debut = if i == 0 { 0 } else { fins[i - 1] };
            hash_one(&&texte[debut..fins[i]])
        };
        self.table.insert_unique(hash_one(&mot), numero, empreinte);
        if let Some(debut) = debut(mot) {
            self.par_debut.entry(debut).or_default().push(numero);
        }
        numero
    }

    /// Les mots plus longs que `prefixe`, d'au moins deux lettres, et qui commencent par lui.
    pub fn qui_commencent(&self, prefixe: &str) -> impl Iterator<Item = u32> + '_ {
        let prefixe = prefixe.to_string();
        let debut = debut(&prefixe).filter(|(_, deuxieme)| deuxieme.is_some());
        let proches = debut.and_then(|d| self.par_debut.get(&d));
        let tous = proches.into_iter().flatten().copied();
        tous.filter(move |n| {
            let mot = self.mot(*n);
            mot.len() > prefixe.len() && mot.starts_with(&prefixe)
        })
    }

    /// Les mots de même première lettre à `au_plus` fautes de `mot` ou moins, lui excepté, avec
    /// leur nombre de fautes. Une faute est une lettre de trop, de moins, changée, ou échangée
    /// avec sa voisine.
    pub fn a_quelques_fautes(&self, mot: &str, au_plus: usize) -> Vec<(u32, usize)> {
        let lettres: Vec<char> = mot.chars().collect();
        let Some(&premiere) = lettres.first() else {
            return Vec::new();
        };
        let bornes = (premiere, None)..=(premiere, Some(char::MAX));
        let mut lignes = Lignes::default();
        let mut trouves = Vec::new();
        for &numero in self.par_debut.range(bornes).flat_map(|(_, mots)| mots) {
            let autre = self.mot(numero);
            // Une lettre prend un à quatre octets : l'écart en octets borne celui en lettres dans
            // un alphabet d'un octet, et ailleurs on compte.
            let longueur = if autre.is_ascii() {
                autre.len()
            } else {
                autre.chars().count()
            };
            if longueur.abs_diff(lettres.len()) > au_plus {
                continue;
            }
            let fautes = lignes.fautes(&lettres, autre, au_plus);
            if (1..=au_plus).contains(&fautes) {
                trouves.push((numero, fautes));
            }
        }
        trouves
    }

    /// Ce qu'il prend en mémoire.
    pub fn octets(&self) -> usize {
        let rangs: usize = (self.par_debut.values())
            .map(|mots| mots.capacity() * size_of::<u32>() + size_of::<(Debut, Vec<u32>)>())
            .sum();
        self.texte.capacity()
            + self.fins.capacity() * size_of::<usize>()
            + self.table.capacity() * (size_of::<u32>() + 1)
            + rangs
    }
}

/// Trois lignes de la table des distances, réutilisées d'un mot à l'autre.
#[derive(Default)]
struct Lignes {
    avant: Vec<usize>,
    dessus: Vec<usize>,
    ici: Vec<usize>,
}

impl Lignes {
    /// Le nombre de fautes entre `a` et `b`, ou un nombre plus grand que `au_plus` (distance de
    /// Damerau et Levenshtein, où une lettre ne se corrige qu'une fois).
    fn fautes(&mut self, a: &[char], b: &str, au_plus: usize) -> usize {
        self.dessus.clear();
        self.dessus.extend(0..=a.len());
        let mut derniere = None;
        for (j, lettre) in b.chars().enumerate() {
            self.ici.clear();
            self.ici.push(j + 1);
            let mut moindre = j + 1;
            for (i, &voulue) in a.iter().enumerate() {
                let changee = self.dessus[i] + usize::from(voulue != lettre);
                let mut n = changee.min(self.dessus[i + 1] + 1).min(self.ici[i] + 1);
                if i > 0 && j > 0 && derniere == Some(voulue) && a[i - 1] == lettre {
                    n = n.min(self.avant[i - 1] + 1);
                }
                moindre = moindre.min(n);
                self.ici.push(n);
            }
            if moindre > au_plus {
                return moindre;
            }
            derniere = Some(lettre);
            std::mem::swap(&mut self.avant, &mut self.dessus);
            std::mem::swap(&mut self.dessus, &mut self.ici);
        }
        self.dessus[a.len()]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn de(mots: &[&str]) -> Vocabulaire {
        let mut vocabulaire = Vocabulaire::default();
        for mot in mots {
            vocabulaire.donner(mot);
        }
        vocabulaire
    }

    #[test]
    fn un_mot_garde_son_numero() {
        let mut v = Vocabulaire::default();
        for tour in 0..2 {
            for i in 0..5_000u32 {
                assert_eq!(v.donner(&format!("mot{i}")), i, "au tour {tour}");
            }
        }
        assert_eq!(v.mot(4_321), "mot4321");
        assert_eq!(v.trouver("mot4999"), Some(4_999));
        assert_eq!(v.trouver("mot5000"), None);
        assert_eq!(v.trouver(""), None);
    }

    #[test]
    fn les_mots_qui_commencent_pareil() {
        let v = de(&["migrer", "migration", "mig", "mi", "autre", "été", "étés"]);
        let dits = |p: &str| {
            v.qui_commencent(p)
                .map(|n| v.mot(n).to_string())
                .collect::<Vec<_>>()
        };
        assert_eq!(dits("mig"), ["migrer", "migration"]);
        assert_eq!(dits("ét"), ["été", "étés"]);
        assert_eq!(dits("m"), [""; 0], "une lettre ne dit rien");
        assert_eq!(dits("zz"), [""; 0]);
        assert_eq!(dits(""), [""; 0]);
    }

    #[test]
    fn les_mots_a_quelques_fautes() {
        let v = de(&[
            "obrain", "obrian", "obrai", "obrains", "abrain", "obscur", "o",
        ]);
        let dits = |m: &str, au_plus| {
            let mut dits: Vec<_> = (v.a_quelques_fautes(m, au_plus).into_iter())
                .map(|(n, fautes)| (fautes, v.mot(n).to_string()))
                .collect();
            dits.sort();
            dits.into_iter().map(|(_, m)| m).collect::<Vec<_>>()
        };
        // Deux voisines échangées, une lettre de moins, une de trop. La première est crue.
        assert_eq!(dits("obrain", 1), ["obrai", "obrains", "obrian"]);
        assert_eq!(dits("obrxin", 1), ["obrain"]);
        assert_eq!(dits("obrxin", 2), ["obrain", "obrai", "obrains", "obrian"]);
        assert_eq!(dits("", 2), [""; 0]);
    }
}
