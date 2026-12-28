//! Le résumé des longues chaînes de propriétés (obrain#510).
//!
//! Une propriété réécrite ajoute une entrée à la chaîne de son entité ; aucune n'est réécrite.
//! Lire une clé compare les estampilles de toutes ses entrées, donc parcourt toute la chaîne.
//! Sur un nœud dont une clé a été réécrite 50 000 fois, lire n'importe quelle clé prenait
//! 1,5 ms.
//!
//! Un résumé tient, pour une unité, l'entrée courante de chaque clé, de cette unité à la queue
//! de la chaîne. Un parcours qui l'atteint s'arrête là.
//!
//! # Pourquoi un résumé reste vrai
//!
//! Seule la tête d'une chaîne reçoit des entrées. L'unité qui la suit ne change plus, ni celles
//! d'après, et leurs adresses ne resservent pas. Un résumé ne décrit donc jamais la tête, et
//! vaut aussi quand un autre processus écrit. Deux gardes :
//!
//! - il note la longueur de son unité, et ne sert que si elle est la même ;
//! - une page privée se chaîne sur la tête d'une chaîne, qui peut encore grandir. Personne ne
//!   la lit avant sa publication, et
//!   [`PropsZone::rattacher_page_privee`](crate::props_zone::PropsZone::rattacher_page_privee),
//!   qui la déplace, oublie tous les résumés.
//!
//! # Ce qu'il coûte
//!
//! Il ne vit qu'en mémoire. Une chaîne n'est résumée qu'à sa deuxième lecture en entier : un
//! balayage, qui lit chaque chaîne une fois, n'en fait aucun. Leur taille totale est bornée.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use obrain_common::utils::hash::FxHashMap;

use crate::page::PropertyEntry;

/// Une chaîne de tant d'unités se lit en entier : son résumé ne ferait rien gagner.
pub(crate) const UNITES_SANS_RESUME: u32 = 4;

/// Au-delà, on oublie tous les résumés et on repart de rien.
const POIDS_MAX: usize = 16 << 20;

/// Le nombre de chaînes longues dont on se souvient qu'elles viennent d'être lues.
const VUES: usize = 1 << 10;

/// Ce que dit une chaîne, d'une unité à sa queue.
#[derive(Default)]
pub(crate) struct Resume {
    /// L'entrée courante de chaque clé, effacement compris.
    pub courantes: FxHashMap<u16, PropertyEntry>,
    /// La plus haute estampille, toutes clés confondues.
    pub plus_haute: Option<u64>,
    /// La longueur de l'unité quand le résumé a été fait.
    pub longueur: usize,
}

impl Resume {
    fn poids(&self) -> usize {
        (self.courantes.values())
            .map(|e| size_of::<(u16, PropertyEntry)>() + e.encoded_len())
            .sum()
    }
}

#[derive(Default)]
struct Table {
    par_unite: FxHashMap<u64, Arc<Resume>>,
    poids: usize,
}

/// Les résumés, par adresse d'unité.
pub(crate) struct Resumes {
    table: parking_lot::RwLock<Table>,
    /// Tant qu'aucune chaîne n'est résumée, une lecture ne prend pas le verrou.
    un_au_moins: AtomicBool,
    /// Les queues des dernières chaînes lues en entier.
    vues: Box<[AtomicU64]>,
}

impl Default for Resumes {
    fn default() -> Self {
        Self {
            table: parking_lot::RwLock::default(),
            un_au_moins: AtomicBool::new(false),
            vues: (0..VUES).map(|_| AtomicU64::new(0)).collect(),
        }
    }
}

impl Resumes {
    /// Le résumé de `unite`, longue de `longueur` octets.
    pub(crate) fn de(&self, unite: u64, longueur: usize) -> Option<Arc<Resume>> {
        if !self.un_au_moins.load(Ordering::Relaxed) {
            return None;
        }
        let resume = self.table.read().par_unite.get(&unite).cloned()?;
        (resume.longueur == longueur).then_some(resume)
    }

    /// Cette chaîne, que désigne sa queue, vient-elle d'être lue en entier ? La queue ne change
    /// pas quand la chaîne grandit. Une autre chaîne peut prendre sa place : elle attendra une
    /// lecture de plus.
    pub(crate) fn deja_vue(&self, queue: u64) -> bool {
        let rang = queue.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> (64 - VUES.trailing_zeros());
        let place = &self.vues[usize::try_from(rang).expect("moins de VUES")];
        place.swap(queue, Ordering::Relaxed) == queue
    }

    /// Pose le résumé de `unite`, à la place de celui d'une unité plus ancienne de la chaîne.
    pub(crate) fn poser(&self, unite: u64, resume: Resume, ancienne: Option<u64>) {
        let poids = resume.poids();
        let mut table = self.table.write();
        for remplacee in ancienne.into_iter().chain([unite]) {
            if let Some(remplacee) = table.par_unite.remove(&remplacee) {
                table.poids -= remplacee.poids();
            }
        }
        if table.poids + poids > POIDS_MAX {
            *table = Table::default();
        }
        table.poids += poids;
        table.par_unite.insert(unite, Arc::new(resume));
        self.un_au_moins.store(true, Ordering::Relaxed);
    }

    /// Le contenu de cette unité vient de changer autrement que par un ajout.
    pub(crate) fn oublier(&self, unite: u64) {
        if self.un_au_moins.load(Ordering::Relaxed) {
            let mut table = self.table.write();
            if let Some(resume) = table.par_unite.remove(&unite) {
                table.poids -= resume.poids();
            }
        }
    }

    pub(crate) fn tout_oublier(&self) {
        *self.table.write() = Table::default();
        self.un_au_moins.store(false, Ordering::Relaxed);
    }

    #[cfg(test)]
    pub(crate) fn nombre(&self) -> usize {
        self.table.read().par_unite.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::page::PropertyValue;

    fn resume(longueur: usize, valeurs: usize) -> Resume {
        let e = PropertyEntry::new(1, PropertyValue::ArrI64(vec![0; valeurs]));
        Resume {
            courantes: FxHashMap::from_iter([(1, e)]),
            plus_haute: None,
            longueur,
        }
    }

    #[test]
    fn un_resume_ne_sert_que_pour_son_unite_telle_qu_elle_etait() {
        let resumes = Resumes::default();
        assert!(resumes.de(7, 100).is_none());
        resumes.poser(7, resume(100, 1), None);
        assert!(resumes.de(7, 100).is_some());
        assert!(resumes.de(7, 101).is_none(), "l'unité a grandi");
        assert!(resumes.de(8, 100).is_none(), "une autre unité");

        resumes.poser(9, resume(50, 1), Some(7));
        assert!(resumes.de(7, 100).is_none(), "remplacé");
        assert!(resumes.de(9, 50).is_some());

        resumes.tout_oublier();
        assert!(resumes.de(9, 50).is_none());
    }

    #[test]
    fn la_deuxieme_lecture_d_une_chaine_se_reconnait() {
        let resumes = Resumes::default();
        assert!(!resumes.deja_vue(7));
        assert!(resumes.deja_vue(7));
        assert!(!resumes.deja_vue(8));
        // Un balayage finit par prendre toutes les places.
        for queue in 100..100_000 {
            assert!(!resumes.deja_vue(queue));
        }
        assert!(!resumes.deja_vue(7));
    }

    #[test]
    fn le_poids_des_resumes_est_borne() {
        let resumes = Resumes::default();
        let un = resume(1, 100_000).poids();
        for unite in 1..100 {
            resumes.poser(unite, resume(1, 100_000), None);
            // Le même, deux fois : il ne compte qu'une.
            resumes.poser(unite, resume(1, 100_000), None);
            let table = resumes.table.read();
            assert_eq!(table.poids, un * table.par_unite.len());
            assert!(table.poids <= POIDS_MAX);
            assert!(table.par_unite.contains_key(&unite));
        }
    }
}
