//! Quelles colonnes ont une valeur, par tranche d'emplacements.
//!
//! Une base a une colonne par clé qui a porté une valeur longue ou un vecteur, et un nœud n'a de
//! valeur que dans une ou deux. Lire un nœud les interrogeait toutes : sur une base réelle de
//! soixante-trois colonnes, 21 µs par nœud, autant de verrous, et une page de fichier par colonne
//! rien que pour y lire « absent ».
//!
//! On retient donc, pour chaque tranche d'emplacements, les colonnes qui y ont peut-être quelque
//! chose. Rien n'est écrit sur le disque : une colonne dit ce que porte une tranche la première
//! fois qu'on l'y cherche, puis chaque écriture le tient à jour. On ne se trompe que dans un
//! sens : une colonne retenue à tort coûte une lecture, une colonne oubliée à tort perdrait une
//! valeur.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use obrain_common::types::PropertyKey;
use obrain_common::utils::hash::FxHashMap;
use parking_lot::{Mutex, RwLock};

use crate::error::SubstrateResult;
use crate::file::ZoneFile;
use crate::verrou_etale::Verrou;

/// Ce qu'une colonne répond d'une tranche.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Examen {
    /// Aucune valeur, ni dans les suivantes jusqu'à celle-ci exclue.
    VideJusqua(u32),
    /// Une valeur au moins, ou peut-être une.
    Pleine,
}

/// Une colonne que l'on sait interroger par tranches.
pub(crate) trait ParTranches {
    /// Ce qui la distingue des autres : sa clé, sa forme.
    type Forme: Copy + PartialEq;
    /// Combien d'emplacements vont ensemble.
    const TRANCHE: u32;
    /// Ce que porte la tranche, sous le verrou de lecture de la colonne : aucun écrivain de ce
    /// processus ne passe entre la réponse et le moment où elle est retenue.
    fn examiner(&self, tranche: u32) -> Examen;
    /// Où cette colonne dit ce qu'elle écrit.
    fn suivre_dans(&mut self, marque: Marque);
}

/// Ce que porte une tranche de `taille` octets d'une zone, la première juste après l'en-tête.
pub(crate) fn examiner(zone: &ZoneFile, en_tete: usize, taille: usize, tranche: u32) -> Examen {
    let debut = en_tete + tranche as usize * taille;
    let trou = (zone.fin_du_trou_releve(debut as u64) as usize).saturating_sub(debut) / taille;
    if let Ok(vides @ 1..) = u32::try_from(trou) {
        return Examen::VideJusqua(tranche.saturating_add(vides));
    }
    let porte = zone.as_slice();
    let ici = porte.get(debut..porte.len().min(debut + taille));
    if ici.is_none_or(crate::creux::nul) {
        Examen::VideJusqua(tranche + 1)
    } else {
        Examen::Pleine
    }
}

const PAR_GROUPE: usize = 64;
const GROUPES: usize = 16;

/// Une liste qui ne fait que grandir, lue sans verrou.
struct Suite<T> {
    /// Le segment `k` a `BASE << k` places.
    segments: [OnceLock<Box<[T]>>; 32],
}

const BASE: usize = 64;

impl<T: Default> Suite<T> {
    fn new() -> Self {
        Self {
            segments: std::array::from_fn(|_| OnceLock::new()),
        }
    }

    fn situer(rang: usize) -> (usize, usize) {
        let k = (rang / BASE + 1).ilog2() as usize;
        (k, rang - BASE * ((1 << k) - 1))
    }

    fn lire(&self, rang: usize) -> Option<&T> {
        let (k, reste) = Self::situer(rang);
        self.segments.get(k)?.get()?.get(reste)
    }

    fn place(&self, rang: usize) -> &T {
        let (k, reste) = Self::situer(rang);
        let segment = self.segments[k].get_or_init(|| {
            (0..BASE << k)
                .map(|_| T::default())
                .collect::<Vec<_>>()
                .into()
        });
        &segment[reste]
    }

    fn toutes(&self) -> impl Iterator<Item = &T> {
        self.segments.iter().filter_map(OnceLock::get).flatten()
    }
}

/// Un bit par colonne du groupe.
#[derive(Default)]
struct Mots {
    /// Cette colonne a été interrogée sur cette tranche.
    vues: AtomicU64,
    /// Elle y a, ou y a eu, une valeur.
    pleines: AtomicU64,
}

/// Ce que l'on sait de chaque tranche, pour toutes les colonnes d'un registre et d'un genre.
pub(crate) struct Presences {
    groupes: [Suite<Mots>; GROUPES],
}

impl Presences {
    fn new() -> Self {
        Self {
            groupes: std::array::from_fn(|_| Suite::new()),
        }
    }

    fn noter(&self, rang: usize, tranche: u32) {
        if let Some(groupe) = self.groupes.get(rang / PAR_GROUPE) {
            (groupe.place(tranche as usize).pleines)
                .fetch_or(1 << (rang % PAR_GROUPE), Ordering::Release);
        }
    }
}

/// Où une colonne dit ce qu'elle écrit : sa place dans les [`Presences`].
#[derive(Clone)]
pub(crate) struct Marque {
    presences: Arc<Presences>,
    rang: usize,
}

impl std::fmt::Debug for Marque {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Marque({})", self.rang)
    }
}

impl Marque {
    /// `tranche` va porter une valeur. À dire avant de l'écrire, sous le verrou d'écriture de la
    /// colonne.
    pub(crate) fn noter(&self, tranche: u32) {
        self.presences.noter(self.rang, tranche);
    }

    /// Ce que portent les tranches a pu changer sans que cette colonne l'ait dit : tout est à
    /// redemander. Sous le verrou d'écriture de la colonne.
    pub(crate) fn oublier(&self) {
        if let Some(groupe) = self.presences.groupes.get(self.rang / PAR_GROUPE) {
            for mots in groupe.toutes() {
                (mots.vues).fetch_and(!(1 << (self.rang % PAR_GROUPE)), Ordering::Release);
            }
        }
    }
}

/// Une colonne d'un registre.
pub(crate) struct Colonne<C: ParTranches> {
    pub(crate) cle: PropertyKey,
    pub(crate) forme: C::Forme,
    pub(crate) ecrivain: Arc<RwLock<C>>,
    presences: Arc<Presences>,
    rang: usize,
    /// Une autre, d'une autre forme, tient cette clé.
    remplacee: AtomicBool,
}

impl<C: ParTranches> Colonne<C> {
    /// `false` : `slot` n'a pas de valeur dans cette colonne.
    pub(crate) fn a_lire(&self, slot: u32) -> bool {
        let Some(groupe) = self.presences.groupes.get(self.rang / PAR_GROUPE) else {
            return true;
        };
        let tranche = slot / C::TRANCHE;
        let mots = groupe.place(tranche as usize);
        let bit = 1 << (self.rang % PAR_GROUPE);
        // Les vues d'abord : qui voit une réponse retenue voit aussi ce qui a été écrit depuis.
        let vue = mots.vues.load(Ordering::Acquire) & bit != 0;
        mots.pleines.load(Ordering::Acquire) & bit != 0
            || (!vue && self.interroger(groupe, tranche))
    }

    #[cold]
    fn interroger(&self, groupe: &Suite<Mots>, tranche: u32) -> bool {
        let bit = 1 << (self.rang % PAR_GROUPE);
        let colonne = self.ecrivain.read();
        match colonne.examiner(tranche) {
            Examen::Pleine => {
                groupe
                    .place(tranche as usize)
                    .pleines
                    .fetch_or(bit, Ordering::Release);
                true
            }
            Examen::VideJusqua(fin) => {
                for t in tranche..fin.max(tranche + 1) {
                    groupe
                        .place(t as usize)
                        .vues
                        .fetch_or(bit, Ordering::Release);
                }
                false
            }
        }
    }
}

/// Les colonnes d'un registre, pour un genre d'entité. Elles s'ajoutent et ne s'en vont pas.
pub(crate) struct Colonnes<C: ParTranches> {
    /// Une place par colonne, dans l'ordre où elles sont arrivées.
    liste: Suite<OnceLock<Colonne<C>>>,
    nombre: AtomicUsize,
    /// Le rang de la colonne d'une clé.
    par_cle: Verrou<FxHashMap<PropertyKey, usize>>,
    ajout: Mutex<()>,
    presences: Arc<Presences>,
}

impl<C: ParTranches> Colonnes<C> {
    pub(crate) fn new() -> Self {
        Self {
            liste: Suite::new(),
            nombre: AtomicUsize::new(0),
            par_cle: Verrou::new(FxHashMap::default()),
            ajout: Mutex::new(()),
            presences: Arc::new(Presences::new()),
        }
    }

    fn au_rang(&self, rang: usize) -> Option<&Colonne<C>> {
        self.liste.lire(rang)?.get()
    }

    pub(crate) fn toutes(&self) -> impl Iterator<Item = &Colonne<C>> {
        (0..self.nombre.load(Ordering::Acquire)).filter_map(|rang| self.au_rang(rang))
    }

    /// La colonne de cette clé.
    pub(crate) fn de(&self, cle: &PropertyKey) -> Option<&Colonne<C>> {
        if self.nombre.load(Ordering::Acquire) == 0 {
            return None;
        }
        let rang = *self.par_cle.read().get(cle)?;
        self.au_rang(rang)
    }

    pub(crate) fn de_forme(&self, forme: C::Forme) -> Option<&Colonne<C>> {
        self.toutes().find(|c| c.forme == forme)
    }

    /// La colonne de cette forme, ouverte par `ouvrir` si elle n'est pas là. La clé reste à la
    /// colonne qui la tient déjà.
    pub(crate) fn ouvrir(
        &self,
        cle: &PropertyKey,
        forme: C::Forme,
        ouvrir: impl FnOnce() -> SubstrateResult<C>,
    ) -> SubstrateResult<&Colonne<C>> {
        if let Some(c) = self.de(cle).filter(|c| c.forme == forme) {
            return Ok(c);
        }
        let _seul = self.ajout.lock();
        if let Some(c) = self.de_forme(forme) {
            return Ok(c);
        }
        let mut ecrivain = ouvrir()?;
        let rang = self.nombre.load(Ordering::Relaxed);
        ecrivain.suivre_dans(Marque {
            presences: Arc::clone(&self.presences),
            rang,
        });
        let cle = PropertyKey::new(crate::noms_durables::nom(cle.as_str()));
        let mut par_cle = self.par_cle.write();
        let colonne = self.liste.place(rang).get_or_init(|| Colonne {
            cle: cle.clone(),
            forme,
            ecrivain: Arc::new(RwLock::new(ecrivain)),
            presences: Arc::clone(&self.presences),
            rang,
            remplacee: AtomicBool::new(par_cle.contains_key(&cle)),
        });
        self.nombre.store(rang + 1, Ordering::Release);
        par_cle.entry(cle).or_insert(rang);
        Ok(colonne)
    }

    /// Donne sa clé à cette colonne, quelle que soit celle qui la tenait.
    pub(crate) fn imposer(&self, colonne: &Colonne<C>) {
        let mut par_cle = self.par_cle.write();
        let avant = par_cle.insert(colonne.cle.clone(), colonne.rang);
        if let Some(avant) = avant.and_then(|rang| self.au_rang(rang)) {
            avant.remplacee.store(true, Ordering::Release);
        }
        colonne.remplacee.store(false, Ordering::Release);
    }

    /// Donne à `recevoir` chaque colonne où `slot` a peut-être une valeur.
    pub(crate) fn pour(&self, slot: u32, mut recevoir: impl FnMut(&Colonne<C>)) {
        let nombre = self.nombre.load(Ordering::Acquire);
        let tranche = slot / C::TRANCHE;
        for (g, premier) in (0..nombre).step_by(PAR_GROUPE).enumerate() {
            let ici = (nombre - premier).min(PAR_GROUPE);
            let mut a_voir = u64::MAX >> (PAR_GROUPE - ici);
            if let Some(groupe) = self.presences.groupes.get(g)
                && let Some(mots) = groupe.lire(tranche as usize)
            {
                // Voir [`Colonne::a_lire`] pour l'ordre.
                let vues = mots.vues.load(Ordering::Acquire);
                a_voir &= mots.pleines.load(Ordering::Acquire) | !vues;
            }
            while a_voir != 0 {
                let rang = premier + a_voir.trailing_zeros() as usize;
                a_voir &= a_voir - 1;
                if let Some(colonne) = self.au_rang(rang)
                    && colonne.a_lire(slot)
                    && !colonne.remplacee.load(Ordering::Acquire)
                {
                    recevoir(colonne);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn a_interroger(&self, slot: u32) -> usize {
        let mut combien = 0;
        self.pour(slot, |_| combien += 1);
        combien
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Une colonne en mémoire, qui compte combien de fois on l'interroge.
    struct Jouet {
        valeurs: Vec<bool>,
        marque: Option<Marque>,
        questions: AtomicUsize,
    }

    impl ParTranches for Jouet {
        type Forme = usize;
        const TRANCHE: u32 = 4;
        fn examiner(&self, tranche: u32) -> Examen {
            self.questions.fetch_add(1, Ordering::Relaxed);
            let debut = tranche as usize * 4;
            let pleine = |t: usize| self.valeurs.iter().skip(t * 4).take(4).any(|v| *v);
            if pleine(tranche as usize) {
                return Examen::Pleine;
            }
            let suite = (debut..self.valeurs.len()).find(|i| self.valeurs[*i]);
            Examen::VideJusqua(suite.unwrap_or(self.valeurs.len()) as u32 / 4)
        }
        fn suivre_dans(&mut self, marque: Marque) {
            self.marque = Some(marque);
        }
    }

    impl Jouet {
        fn new(places: usize) -> Self {
            Self {
                valeurs: vec![false; places],
                marque: None,
                questions: AtomicUsize::new(0),
            }
        }
        fn ecrire(&mut self, slot: usize) {
            self.marque.as_ref().unwrap().noter(slot as u32 / 4);
            self.valeurs[slot] = true;
        }
    }

    fn ajouter(colonnes: &Colonnes<Jouet>, rang: usize, jouet: Jouet) -> &Colonne<Jouet> {
        let cle = PropertyKey::new(format!("c{rang}"));
        colonnes.ouvrir(&cle, rang, || Ok(jouet)).unwrap()
    }

    #[test]
    fn une_suite_garde_ses_places_quand_elle_grandit() {
        let s: Suite<AtomicU64> = Suite::new();
        for rang in [0, 63, 64, 191, 192, 100_000] {
            s.place(rang).store(rang as u64 + 1, Ordering::Relaxed);
        }
        for rang in [0, 63, 64, 191, 192, 100_000] {
            assert_eq!(
                s.lire(rang).unwrap().load(Ordering::Relaxed),
                rang as u64 + 1
            );
        }
        assert!(s.lire(10_000_000).is_none());
        assert_eq!(
            s.toutes()
                .filter(|v| v.load(Ordering::Relaxed) != 0)
                .count(),
            6
        );
    }

    #[test]
    fn seules_les_colonnes_qui_ont_la_valeur_sont_rendues_puis_plus_interrogees() {
        let colonnes = Colonnes::new();
        // Au-delà des groupes, une colonne est toujours à lire.
        let combien = GROUPES * PAR_GROUPE + 3;
        let toutes: Vec<_> = (0..combien)
            .map(|i| {
                let mut jouet = Jouet::new(40);
                jouet.valeurs[i % 40] = true;
                ajouter(&colonnes, i, jouet)
            })
            .collect();
        for _ in 0..3 {
            for slot in 0..40 {
                let mut vues = Vec::new();
                colonnes.pour(slot, |c| vues.push(c.cle.clone()));
                for (i, c) in toutes.iter().enumerate() {
                    let ici = i % 40 / 4 == slot as usize / 4;
                    assert_eq!(vues.contains(&c.cle), ici || i >= GROUPES * PAR_GROUPE);
                }
            }
        }
        for c in &toutes[..GROUPES * PAR_GROUPE] {
            let questions = c.ecrivain.read().questions.load(Ordering::Relaxed);
            assert!(questions <= 3, "{questions} questions pour trois réponses");
        }
    }

    #[test]
    fn une_ecriture_se_voit_dans_une_tranche_dite_vide() {
        let colonnes = Colonnes::new();
        let c = ajouter(&colonnes, 0, Jouet::new(40));
        assert_eq!(colonnes.a_interroger(9), 0);
        assert!(!c.a_lire(9));
        c.ecrivain.write().ecrire(9);
        assert_eq!(colonnes.a_interroger(9), 1);
        assert!(c.a_lire(9));
        assert!(!c.a_lire(20));
    }

    #[test]
    fn une_colonne_oubliee_se_redemande() {
        let colonnes = Colonnes::new();
        let c = ajouter(&colonnes, 0, Jouet::new(40));
        assert!(!c.a_lire(9));
        // Écrit sans rien dire.
        c.ecrivain.write().valeurs[9] = true;
        assert!(!c.a_lire(9));
        c.ecrivain.write().marque.clone().unwrap().oublier();
        assert!(c.a_lire(9));
    }

    #[test]
    fn une_cle_reste_a_sa_colonne_sauf_si_on_l_impose_a_une_autre() {
        let colonnes = Colonnes::new();
        let cle = PropertyKey::new("c");
        let plein = |forme| {
            let mut jouet = Jouet::new(4);
            jouet.valeurs[forme] = true;
            jouet
        };
        assert!(colonnes.de(&cle).is_none());
        let une = colonnes.ouvrir(&cle, 1, || Ok(plein(1))).unwrap();
        assert_eq!(
            colonnes.ouvrir(&cle, 1, || unreachable!()).unwrap().rang,
            une.rang
        );
        let autre = colonnes.ouvrir(&cle, 2, || Ok(plein(2))).unwrap();
        let formes = || {
            let mut vues = Vec::new();
            colonnes.pour(0, |c| vues.push(c.forme));
            (colonnes.de(&cle).unwrap().forme, vues)
        };
        assert_eq!(formes(), (1, vec![1]));
        colonnes.imposer(autre);
        assert_eq!(formes(), (2, vec![2]));
        assert_eq!(colonnes.toutes().count(), 2);
        assert_eq!(colonnes.de_forme(1).unwrap().rang, une.rang);
        assert!(
            colonnes
                .ouvrir(&PropertyKey::new("d"), 3, || {
                    Err(crate::error::SubstrateError::BadMagic)
                })
                .is_err()
        );
        assert_eq!(colonnes.toutes().count(), 2);
    }

    #[test]
    fn un_lecteur_ne_manque_jamais_une_ecriture_finie() {
        for _ in 0..200 {
            let colonnes = Colonnes::new();
            let c = ajouter(&colonnes, 0, Jouet::new(400));
            let ecrit = AtomicUsize::new(0);
            std::thread::scope(|s| {
                s.spawn(|| {
                    for slot in 0..400 {
                        c.ecrivain.write().ecrire(slot);
                        ecrit.store(slot + 1, Ordering::Release);
                    }
                });
                s.spawn(|| {
                    let mut n = 0;
                    while n < 400 {
                        n = ecrit.load(Ordering::Acquire);
                        for slot in (0..n).rev().take(9) {
                            assert_eq!(colonnes.a_interroger(slot as u32), 1, "slot {slot}");
                        }
                        // Et celles d'après, encore vides, que l'écrivain va remplir.
                        for slot in n..(n + 9).min(400) {
                            colonnes.a_interroger(slot as u32);
                        }
                    }
                });
            });
        }
    }
}
