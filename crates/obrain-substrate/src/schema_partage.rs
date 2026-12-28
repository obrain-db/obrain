//! ── LE SCHÉMA QUI CHANGE PENDANT QUE D'AUTRES ÉCRIVENT ──────────────────────
//!
//! Types, contraintes et procédures vivent dans la mémoire de chaque processus, relus de leurs
//! fichiers à l'ouverture. En écriture partagée, un autre processus peut les changer ensuite.
//! Deux mots de `substrate.alloc` le disent :
//!
//! - la **génération du schéma** : impaire pendant qu'il change, paire sinon. Qui en voit une
//!   nouvelle relit les fichiers ; qui commence une transaction attend qu'elle soit paire ;
//! - la **génération des contraintes** : elle avance quand une contrainte entre en vigueur.
//!
//! ## Une contrainte neuve ne laisse passer personne
//!
//! Une transaction commencée avant elle a pu écrire sans être contrôlée. De deux choses l'une :
//!
//! - ses écritures étaient déjà posées quand la contrainte est entrée en vigueur : elles sont en
//!   attente, et la création attend leur fin avant d'examiner les données ;
//! - elles l'ont été après : la transaction voit, à sa validation, que la génération a avancé,
//!   et reçoit un conflit. Une requête seule se rejoue, contrôlée cette fois.
//!
//! La création fait avancer la génération PUIS regarde les attentes ; la transaction pose son
//! écriture PUIS lit la génération. L'une des deux voit l'autre.

use std::sync::atomic::{AtomicU64, Ordering, fence};
use std::time::Duration;

use web_time::Instant;

use crate::borne_allocation::{Section, VerrouEntite};
use crate::store::SubstrateStore;

/// Les deux générations d'une base que ce processus est seul à écrire.
#[derive(Debug, Default)]
pub(crate) struct Generations {
    pub(crate) schema: AtomicU64,
    pub(crate) contraintes: AtomicU64,
}

/// Le schéma change : tenu par une seule instruction, tous processus confondus.
pub struct ChangementDeSchema<'a> {
    store: &'a SubstrateStore,
    annonce: bool,
    _section: Option<VerrouEntite<'a>>,
}

impl ChangementDeSchema<'_> {
    /// Les fichiers vont changer : personne ne commence de transaction jusqu'à la fin.
    pub fn annoncer(&mut self) {
        if !std::mem::replace(&mut self.annonce, true) {
            self.store
                .generations()
                .schema
                .fetch_add(1, Ordering::SeqCst);
        }
    }

    /// Une contrainte est en vigueur dans ce processus : ce qui a commencé avant elle ne sera
    /// pas validé. À appeler avant d'examiner les données.
    pub fn contraindre(&mut self) {
        self.annoncer();
        self.store
            .generations()
            .contraintes
            .fetch_add(1, Ordering::SeqCst);
        fence(Ordering::SeqCst);
    }
}

impl Drop for ChangementDeSchema<'_> {
    fn drop(&mut self) {
        // Avant de rendre la section : le suivant part d'une génération paire.
        if self.annonce {
            self.store
                .generations()
                .schema
                .fetch_add(1, Ordering::SeqCst);
        }
    }
}

/// Voir [`Generations`] ; empruntées à la mémoire partagée, ou à celle du processus.
pub(crate) struct VueDesGenerations<'a> {
    pub(crate) schema: &'a AtomicU64,
    pub(crate) contraintes: &'a AtomicU64,
}

impl SubstrateStore {
    /// Entrer seul dans un changement de schéma. Un autre processus peut l'avoir changé entre-
    /// temps : relire les fichiers d'abord.
    pub fn changer_le_schema(&self) -> ChangementDeSchema<'_> {
        let section = self.section(Section::Schema);
        if section.is_some() {
            self.reprendre_un_changement_abandonne();
        }
        ChangementDeSchema {
            store: self,
            annonce: false,
            _section: section,
        }
    }

    /// La section `Schema` est tenue. Une génération impaire est celle d'un processus mort au
    /// milieu : ses fichiers sont entiers, l'ancien ou le nouveau.
    fn reprendre_un_changement_abandonne(&self) {
        let generation = self.generations().schema;
        if !generation.load(Ordering::SeqCst).is_multiple_of(2) {
            generation.fetch_add(1, Ordering::SeqCst);
        }
    }

    /// La génération du schéma qu'un autre processus peut changer, ou `None` si aucun ne le
    /// peut. Impaire : elle est en train de changer.
    #[inline]
    #[must_use]
    pub fn generation_du_schema(&self) -> Option<u64> {
        self.suit_des_pairs()
            .then(|| self.generations().schema.load(Ordering::SeqCst))
    }

    /// Comme [`Self::generation_du_schema`], une fois le changement en cours achevé.
    #[must_use]
    pub fn generation_stable_du_schema(&self) -> Option<u64> {
        loop {
            let generation = self.generation_du_schema()?;
            if generation.is_multiple_of(2) {
                return Some(generation);
            }
            let _section = self.section(Section::Schema);
            self.reprendre_un_changement_abandonne();
        }
    }

    /// Voir l'en-tête du module.
    #[inline]
    #[must_use]
    pub fn generation_des_contraintes(&self) -> u64 {
        self.generations().contraintes.load(Ordering::SeqCst)
    }

    /// Cette transaction a-t-elle écrit quelque chose ? Vu après son écriture, avant la
    /// génération que l'appelant lit ensuite.
    #[must_use]
    pub fn transaction_a_ecrit(&self, tx: u64) -> bool {
        let ecrit = self.attentes().lire().d_ici(tx);
        fence(Ordering::SeqCst);
        ecrit
    }

    /// Attend que les autres transactions qui ont écrit, ici ou dans un autre processus, soient
    /// closes. `false` : l'une d'elles dure plus que `au_plus`.
    pub fn attendre_les_autres(&self, lecteur: u64, au_plus: Duration) -> bool {
        let debut = Instant::now();
        loop {
            self.suivre_les_pairs();
            if !self.attentes().d_autres_que(lecteur) {
                return true;
            }
            self.defaire_les_orphelines();
            if debut.elapsed() >= au_plus {
                return !self.attentes().d_autres_que(lecteur);
            }
            std::thread::sleep(Duration::from_micros(200));
        }
    }
}
