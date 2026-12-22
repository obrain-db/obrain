//! `EagerOperator` : va au bout d'une clause d'écriture avant que la suite ne
//! commence (obrain-db/obrain#516).
//!
//! L'exécution est tirée par le haut. Un `LIMIT`, un `FINISH` (traduit en
//! `LIMIT 0`) ou une jointure dont un côté est vide cessent de tirer ; une
//! écriture située plus bas ne reçoit alors jamais le reste de ses lignes, sans
//! la moindre erreur. En openCypher, une clause d'écriture s'applique à TOUTES
//! ses lignes : « LIMIT n'arrête pas les effets de bord ».
//!
//! Cet opérateur enveloppe l'opérateur d'écriture. Au premier `next()`, il le
//! tire jusqu'à épuisement — les écritures ont lieu, dans l'ordre, une seule
//! fois — et garde les lignes produites pour les rendre ensuite, inchangées et
//! dans le même ordre. Une erreur de l'enfant est rendue telle quelle, au même
//! `next()` que celui qui la déclenche.
//!
//! Le planificateur ne l'insère QUE sous un opérateur qui peut s'arrêter tôt :
//! une écriture dont la suite consomme tout reste en flux, sans matérialisation.
//!
//! Il reste un cas où personne ne tire : `LIMIT 0` (donc `FINISH`) ne tire pas
//! son enfant, et une jointure à droite vide ne tire pas sa gauche.
//! [`FinirLesEcrituresOperator`], posé à la racine du plan, épuise alors les
//! écritures encore en attente quand le flux se termine, dans l'ordre où elles
//! ont été planifiées, la plus extérieure d'abord (elle tire les plus profondes
//! et leur laisse livrer leurs lignes), chacune une seule fois, sans garder les
//! lignes de sortie. Le planificateur ne lui confie pas les écritures
//! d'une branche CONDITIONNELLE (droite d'un `OTHERWISE`, d'une jointure) :
//! celles-là ne s'exécutent que si leur branche est réellement tirée.
//!
//! MÉMOIRE : les lignes gardées sont bornées par le `LIMIT k` quand il est
//! juste au-dessus (k lignes au plus, zéro pour `FINISH`) ; sinon elles sont
//! gardées jusqu'à leur lecture.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use super::{Operator, OperatorError, OperatorResult};
use crate::execution::chunk::DataChunk;

struct Etat {
    child: Box<dyn Operator>,
    /// Lignes produites par l'enfant pendant l'épuisement, dans l'ordre.
    tampon: VecDeque<DataChunk>,
    /// L'enfant a été tiré jusqu'au bout, ou l'épuisement a échoué : on ne le
    /// tire plus, donc ses écritures ne sont jamais rejouées.
    epuise: bool,
    /// Erreur survenue pendant l'épuisement : rendue une seule fois.
    erreur: Option<OperatorError>,
    /// Nombre de lignes que la suite peut encore lire (`LIMIT k` juste
    /// au-dessus, à lignes constantes) : au-delà, les lignes produites sont
    /// jetées au lieu d'être gardées. `None` : pas de borne connue.
    plafond: Option<usize>,
    /// Lignes déjà gardées dans le tampon depuis le dernier `reset`.
    gardees: usize,
}

impl Etat {
    /// `jeter` : personne ne lira les lignes (fin de flux) — on écrit, on ne
    /// garde rien.
    fn epuiser(&mut self, jeter: bool) {
        if self.epuise {
            return;
        }
        self.epuise = true;
        loop {
            match self.child.next() {
                Ok(Some(chunk)) => {
                    // Un `LIMIT k` ne lit jamais plus de k lignes : un morceau
                    // entier de trop ne change rien à ce qu'il rend.
                    let plein = self.plafond.is_some_and(|p| self.gardees >= p);
                    if !jeter && !plein {
                        self.gardees += chunk.row_count();
                        self.tampon.push_back(chunk);
                    }
                }
                Ok(None) => return,
                Err(e) => {
                    // L'erreur passe avant les lignes déjà produites, comme
                    // dans l'exécution en flux.
                    self.tampon.clear();
                    self.erreur = Some(e);
                    return;
                }
            }
        }
    }
}

fn verrou(etat: &Mutex<Etat>) -> MutexGuard<'_, Etat> {
    etat.lock().unwrap_or_else(|e| e.into_inner())
}

/// Prise sur une écriture enveloppée, pour l'épuiser sans la tirer par le haut.
#[derive(Clone)]
pub struct EcritureEnAttente {
    etat: Arc<Mutex<Etat>>,
}

impl EcritureEnAttente {
    /// Épuise l'écriture si ce n'est pas déjà fait. Rend l'erreur survenue
    /// pendant l'épuisement, qu'elle ait été déclenchée ici ou par un `next()`
    /// antérieur non encore rendu.
    fn finir(&self) -> Result<(), OperatorError> {
        let mut e = verrou(&self.etat);
        e.epuiser(true);
        match e.erreur.take() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// Épuise l'enfant EN GARDANT ses lignes (elles seront rendues par l'`EagerOperator`
    /// à qui la suite les tire). Sert à faire passer une clause avant une lecture que la
    /// suite évalue plus tôt qu'elle ne tirerait la clause (obrain#522).
    ///
    /// # Errors
    ///
    /// L'erreur survenue pendant l'épuisement : elle n'est rendue qu'une fois.
    pub fn forcer(&self) -> Result<(), OperatorError> {
        let mut e = verrou(&self.etat);
        e.epuiser(false);
        match e.erreur.take() {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

/// Épuise son enfant (une écriture) avant de rendre la première ligne.
pub struct EagerOperator {
    etat: Arc<Mutex<Etat>>,
}

impl EagerOperator {
    /// Enveloppe `child`, une clause d'écriture. La prise rendue permet à
    /// [`FinirLesEcrituresOperator`] de l'épuiser si personne ne la tire.
    ///
    /// `plafond` : nombre de lignes que la suite lira au plus, s'il est connu ;
    /// les lignes au-delà sont écrites mais pas gardées.
    pub fn new(child: Box<dyn Operator>, plafond: Option<usize>) -> (Self, EcritureEnAttente) {
        let etat = Arc::new(Mutex::new(Etat {
            child,
            tampon: VecDeque::new(),
            epuise: false,
            erreur: None,
            plafond,
            gardees: 0,
        }));
        (
            Self {
                etat: Arc::clone(&etat),
            },
            EcritureEnAttente { etat },
        )
    }
}

impl Operator for EagerOperator {
    fn next(&mut self) -> OperatorResult {
        let mut e = verrou(&self.etat);
        e.epuiser(false);
        if let Some(err) = e.erreur.take() {
            return Err(err);
        }
        Ok(e.tampon.pop_front())
    }

    fn reset(&mut self) {
        let mut e = verrou(&self.etat);
        e.child.reset();
        e.tampon.clear();
        e.epuise = false;
        e.erreur = None;
        e.gardees = 0;
    }

    fn name(&self) -> &'static str {
        "Eager"
    }
}

/// Racine d'un plan : quand le flux se termine, épuise les écritures que
/// personne n'a tirées (`LIMIT 0`, `FINISH`, jointure à droite vide).
pub struct FinirLesEcrituresOperator {
    child: Box<dyn Operator>,
    en_attente: Vec<EcritureEnAttente>,
    fini: bool,
}

impl FinirLesEcrituresOperator {
    /// `en_attente` : dans l'ordre de planification (les plus profondes d'abord) ;
    /// la fin de flux les épuise en sens inverse.
    pub fn new(child: Box<dyn Operator>, en_attente: Vec<EcritureEnAttente>) -> Self {
        Self {
            child,
            en_attente,
            fini: false,
        }
    }
}

impl Operator for FinirLesEcrituresOperator {
    fn next(&mut self) -> OperatorResult {
        match self.child.next()? {
            Some(chunk) => Ok(Some(chunk)),
            None => {
                if !self.fini {
                    self.fini = true;
                    // La plus EXTÉRIEURE d'abord : en tirant son enfant, elle
                    // tire les écritures plus profondes, qui lui livrent leurs
                    // lignes (`SET … WITH n SET …`). Épuiser la plus profonde
                    // en premier jetterait ces lignes avant la suivante.
                    for ecriture in self.en_attente.iter().rev() {
                        ecriture.finir()?;
                    }
                }
                Ok(None)
            }
        }
    }

    fn reset(&mut self) {
        self.child.reset();
        self.fini = false;
    }

    fn name(&self) -> &'static str {
        self.child.name()
    }
}

/// Une lecture qui doit voir TOUTES les écritures d'une clause précédente (obrain#522).
///
/// Une jointure en boucle imbriquée évalue sa droite (la clause de lecture qui suit)
/// avant de tirer sa gauche (la clause qui écrit) : la lecture ne voit rien. Cet
/// opérateur enveloppe la droite ; à son premier `next()` il épuise d'abord la gauche
/// (enveloppée dans un [`EagerOperator`], dont il tient la prise), puis tire la droite.
pub struct PrealableOperator {
    child: Box<dyn Operator>,
    avant: EcritureEnAttente,
    fait: bool,
}

impl PrealableOperator {
    /// `avant` : prise de la clause qui doit être allée au bout avant que `child` ne lise.
    pub fn new(child: Box<dyn Operator>, avant: EcritureEnAttente) -> Self {
        Self {
            child,
            avant,
            fait: false,
        }
    }
}

impl Operator for PrealableOperator {
    fn next(&mut self) -> OperatorResult {
        if !self.fait {
            self.fait = true;
            self.avant.forcer()?;
        }
        self.child.next()
    }

    fn reset(&mut self) {
        // Dans un sous-plan rejoué ligne par ligne (`Apply`), la clause d'avant l'est aussi
        // (son `Eager` est remis à zéro avec elle) : il faut qu'elle aille de nouveau au bout
        // avant la première lecture de la ligne suivante.
        self.child.reset();
        self.fait = false;
    }

    fn name(&self) -> &'static str {
        self.child.name()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::vector::ValueVector;
    use obrain_common::types::LogicalType;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Une réponse connue d'avance : un lot d'une ligne, ou une panne ; au-delà, la fin.
    #[derive(Clone, Copy)]
    enum Rep {
        Lot(i64),
        Panne,
    }

    /// Un enfant dont on connaît les réponses, dans l'ordre, qui compte ses tirages et se
    /// rejoue après `reset`.
    struct Scenario {
        reponses: Vec<Rep>,
        suite: usize,
        tirages: Arc<AtomicUsize>,
        remises: Arc<AtomicUsize>,
    }

    impl Scenario {
        fn nouveau(reponses: Vec<Rep>) -> (Self, Arc<AtomicUsize>, Arc<AtomicUsize>) {
            let tirages = Arc::new(AtomicUsize::new(0));
            let remises = Arc::new(AtomicUsize::new(0));
            (
                Self {
                    reponses,
                    suite: 0,
                    tirages: Arc::clone(&tirages),
                    remises: Arc::clone(&remises),
                },
                tirages,
                remises,
            )
        }
    }

    impl Operator for Scenario {
        fn next(&mut self) -> OperatorResult {
            self.tirages.fetch_add(1, Ordering::SeqCst);
            let i = self.suite;
            self.suite += 1;
            match self.reponses.get(i) {
                Some(Rep::Lot(v)) => Ok(Some(lot(*v))),
                Some(Rep::Panne) => Err(OperatorError::Execution("écriture refusée".into())),
                None => Ok(None),
            }
        }

        fn reset(&mut self) {
            self.suite = 0;
            self.remises.fetch_add(1, Ordering::SeqCst);
        }

        fn name(&self) -> &'static str {
            "Scenario"
        }
    }

    fn lot(valeur: i64) -> DataChunk {
        let mut col = ValueVector::with_type(LogicalType::Int64);
        col.push_int64(valeur);
        DataChunk::new(vec![col])
    }

    #[test]
    fn eager_rend_l_erreur_de_l_enfant_avant_les_lignes_deja_produites() {
        let (enfant, _, _) = Scenario::nouveau(vec![Rep::Lot(1), Rep::Panne]);
        let (mut eager, _prise) = EagerOperator::new(Box::new(enfant), None);
        assert!(matches!(eager.next(), Err(OperatorError::Execution(_))));
        // L'erreur n'est rendue qu'une fois, et rien du tampon n'est rendu après elle.
        assert!(matches!(eager.next(), Ok(None)));
    }

    #[test]
    fn la_prise_rend_l_erreur_survenue_pendant_l_epuisement_une_seule_fois() {
        let (enfant, tirages, _) = Scenario::nouveau(vec![Rep::Panne]);
        let (_eager, prise) = EagerOperator::new(Box::new(enfant), None);
        assert!(prise.forcer().is_err());
        // Épuisé : l'enfant n'est pas tiré de nouveau, donc ses écritures ne sont pas rejouées.
        assert!(prise.forcer().is_ok());
        assert!(prise.finir().is_ok());
        assert_eq!(tirages.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn finir_rend_l_erreur_de_l_ecriture_non_tiree() {
        let (enfant, _, _) = Scenario::nouveau(vec![Rep::Panne]);
        let (_eager, prise) = EagerOperator::new(Box::new(enfant), None);
        assert!(matches!(
            prise.finir(),
            Err(OperatorError::Execution(m)) if m.contains("refusée")
        ));
    }

    #[test]
    fn la_fin_de_flux_epuise_les_ecritures_en_attente_et_rend_leur_erreur() {
        let (enfant, _, _) = Scenario::nouveau(vec![Rep::Panne]);
        let (_eager, prise) = EagerOperator::new(Box::new(enfant), None);
        let (racine, _, remises) = Scenario::nouveau(vec![]);
        let mut fin = FinirLesEcrituresOperator::new(Box::new(racine), vec![prise]);
        assert!(fin.next().is_err());
        assert_eq!(fin.name(), "Scenario");
        fin.reset();
        assert_eq!(remises.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn prealable_force_la_clause_d_avant_une_seule_fois_puis_la_refait_apres_reset() {
        let (avant, tirages_avant, remises_avant) = Scenario::nouveau(vec![Rep::Lot(1)]);
        let (mut eager, prise) = EagerOperator::new(Box::new(avant), None);
        let (lecture, _, remises_lecture) = Scenario::nouveau(vec![Rep::Lot(9)]);
        let mut prealable = PrealableOperator::new(Box::new(lecture), prise);
        assert_eq!(prealable.name(), "Scenario");

        // La première lecture force la clause d'avant, puis lit.
        assert!(prealable.next().unwrap().is_some());
        assert_eq!(tirages_avant.load(Ordering::SeqCst), 2);
        // Elle ne la force pas de nouveau.
        assert!(prealable.next().unwrap().is_none());
        assert_eq!(tirages_avant.load(Ordering::SeqCst), 2);
        // Les lignes de la clause d'avant restent à rendre à qui la tire.
        assert!(eager.next().unwrap().is_some());

        // Sous un `Apply`, la ligne externe suivante remet les deux à zéro : la clause d'avant
        // va de nouveau au bout avant la lecture.
        eager.reset();
        prealable.reset();
        assert_eq!(remises_avant.load(Ordering::SeqCst), 1);
        assert_eq!(remises_lecture.load(Ordering::SeqCst), 1);
        assert!(prealable.next().unwrap().is_some());
        assert_eq!(tirages_avant.load(Ordering::SeqCst), 4);
    }

    #[test]
    fn prealable_rend_l_erreur_de_la_clause_d_avant_sans_lire() {
        let (avant, _, _) = Scenario::nouveau(vec![Rep::Panne]);
        let (_eager, prise) = EagerOperator::new(Box::new(avant), None);
        let (lecture, tirages_lecture, _) = Scenario::nouveau(vec![Rep::Lot(9)]);
        let mut prealable = PrealableOperator::new(Box::new(lecture), prise);
        assert!(prealable.next().is_err());
        assert_eq!(tirages_lecture.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn eager_garde_les_lignes_dans_l_ordre_et_se_nomme() {
        let (enfant, _, _) = Scenario::nouveau(vec![Rep::Lot(1), Rep::Lot(2)]);
        let (mut eager, _prise) = EagerOperator::new(Box::new(enfant), None);
        assert_eq!(eager.name(), "Eager");
        assert_eq!(eager.next().unwrap().unwrap().row_count(), 1);
        assert_eq!(eager.next().unwrap().unwrap().row_count(), 1);
        assert!(eager.next().unwrap().is_none());
    }
}
