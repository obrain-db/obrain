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
