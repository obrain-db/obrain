//! Les opérateurs propres à SPARQL : ceux qui comparent, trient ou agrègent des termes RDF, et
//! ceux qui tiennent compte d'une variable sans valeur.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use obrain_common::types::{LogicalType, Value};
use obrain_common::utils::cancel::{self, Vigie};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{HashKey, Operator, OperatorError};

use super::expressions::{Expression, calculer};
use super::termes::{Nature, Nombre, canonique, en_terme, rendue};
use crate::query::plan::{AggregateFunction, BinaryOp};

const TAILLE_D_UN_LOT: usize = 1024;

type Rangee = Vec<Value>;

/// Les lignes à rendre.
struct Sortie {
    lot: DataChunk,
    lignes: usize,
}

impl Sortie {
    fn new(colonnes: usize) -> Self {
        let types = vec![LogicalType::Any; colonnes];
        Self {
            lot: DataChunk::with_capacity(&types, TAILLE_D_UN_LOT),
            lignes: 0,
        }
    }

    fn ajouter(&mut self, valeurs: impl IntoIterator<Item = Value>) {
        for (colonne, valeur) in valeurs.into_iter().enumerate() {
            if let Some(colonne) = self.lot.column_mut(colonne) {
                colonne.push_value(valeur);
            }
        }
        self.lignes += 1;
    }

    fn est_pleine(&self) -> bool {
        self.lignes >= TAILLE_D_UN_LOT
    }

    fn finir(mut self) -> Option<DataChunk> {
        self.lot.set_count(self.lignes);
        (self.lignes > 0).then_some(self.lot)
    }
}

/// Un opérateur, lu ligne par ligne.
pub(super) struct Lecteur {
    operateur: Box<dyn Operator>,
    colonnes: usize,
    lot: Option<(DataChunk, std::vec::IntoIter<usize>)>,
}

impl Lecteur {
    pub(super) fn new(operateur: Box<dyn Operator>, colonnes: usize) -> Self {
        Self {
            operateur,
            colonnes,
            lot: None,
        }
    }

    fn suivante(&mut self) -> Result<Option<Rangee>, OperatorError> {
        loop {
            if let Some((lot, lignes)) = &mut self.lot
                && let Some(ligne) = lignes.next()
            {
                let valeur = |rang| {
                    lot.column(rang)
                        .and_then(|colonne| colonne.get_value(ligne))
                };
                let rangee = (0..self.colonnes).map(|rang| valeur(rang).unwrap_or(Value::Null));
                return Ok(Some(rangee.collect()));
            }
            // Un tri ou un agrégat lit toute son entrée d'un coup : il s'arrête ici.
            cancel::check()?;
            let Some(lot) = self.operateur.next()? else {
                self.lot = None;
                return Ok(None);
            };
            let lignes: Vec<usize> = lot.selected_indices().collect();
            self.lot = Some((lot, lignes.into_iter()));
        }
    }

    fn toutes(&mut self) -> Result<Vec<Rangee>, OperatorError> {
        std::iter::from_fn(|| self.suivante().transpose()).collect()
    }

    fn reset(&mut self) {
        self.operateur.reset();
        self.lot = None;
    }
}

/// La valeur d'une colonne de `rangee`.
fn colonne(rangee: &Rangee) -> impl Fn(usize) -> Option<Value> {
    |rang| rangee.get(rang).cloned()
}

// ---------------------------------------------------------------------------
// Des colonnes : une projection, un `BIND`
// ---------------------------------------------------------------------------

/// Ce que porte une colonne de sortie.
pub(super) enum Colonne {
    Copie(usize),
    Calcul(Expression),
}

/// Rend, pour chaque ligne, les colonnes demandées.
pub(super) struct Colonnes {
    pub entree: Box<dyn Operator>,
    pub colonnes: Vec<Colonne>,
}

impl Operator for Colonnes {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let Some(lot) = self.entree.next()? else {
            return Ok(None);
        };
        let mut sortie = Sortie::new(self.colonnes.len());
        for ligne in lot.selected_indices() {
            let lue = |rang: usize| lot.column(rang)?.get_value(ligne);
            sortie.ajouter(self.colonnes.iter().map(|colonne| {
                let valeur = match colonne {
                    Colonne::Copie(rang) => lue(*rang),
                    Colonne::Calcul(expression) => expression.valeur(&lue).map(canonique),
                };
                valeur.unwrap_or(Value::Null)
            }));
        }
        // Un lot dont le filtre n'a rien gardé n'est pas la fin.
        let lignes = sortie.lignes;
        sortie.lot.set_count(lignes);
        Ok(Some(sortie.lot))
    }

    fn reset(&mut self) {
        self.entree.reset();
    }

    fn name(&self) -> &'static str {
        "RdfColonnes"
    }
}

/// Ce que reçoit l'appelant : chaque terme devient une valeur ordinaire.
pub(super) struct Rendre(pub Box<dyn Operator>);

impl Operator for Rendre {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let Some(lot) = self.0.next()? else {
            return Ok(None);
        };
        let colonnes = lot.column_count();
        let mut sortie = Sortie::new(colonnes);
        for ligne in lot.selected_indices() {
            sortie.ajouter((0..colonnes).map(|rang| {
                let valeur = lot.column(rang).and_then(|c| c.get_value(ligne));
                rendue(valeur.unwrap_or(Value::Null))
            }));
        }
        let lignes = sortie.lignes;
        sortie.lot.set_count(lignes);
        Ok(Some(sortie.lot))
    }

    fn reset(&mut self) {
        self.0.reset();
    }

    fn name(&self) -> &'static str {
        "RdfRendre"
    }
}

// ---------------------------------------------------------------------------
// Une jointure
// ---------------------------------------------------------------------------

/// Ce qu'une jointure garde.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Garde {
    /// Chaque accord entre une ligne de gauche et une de droite.
    Accords,
    /// `OPTIONAL` : les accords, et la ligne de gauche qui n'en a aucun.
    AccordsOuGauche,
    /// `EXISTS`, `NOT EXISTS` : la ligne de gauche, si elle a un accord, ou si elle n'en a pas.
    Gauche { si_accord: bool },
    /// `MINUS` : la ligne de gauche, sauf si une ligne de droite s'accorde avec elle et partage
    /// au moins une valeur.
    GaucheMoinsDroite,
}

/// Joint deux côtés sur les variables qu'ils partagent.
///
/// Une variable sans valeur s'accorde avec toute valeur, et prend celle de l'autre côté. Une
/// jointure par hachage la traitait comme une valeur de plus.
pub(super) struct Jointure {
    pub gauche: Lecteur,
    pub droite: Lecteur,
    pub garde: Garde,
    /// Les colonnes des variables partagées, à gauche et à droite.
    pub partagees: Vec<(usize, usize)>,
    /// Les colonnes que seule la droite porte.
    pub ajoutees: Vec<usize>,
    /// Ce que doit vérifier la ligne jointe : le `FILTER` d'un `OPTIONAL`, ou d'un `EXISTS`.
    pub condition: Option<Expression>,
    pub etat: Etat,
}

#[derive(Default)]
pub(super) struct Etat {
    droite: Option<Droite>,
    courante: Option<Courante>,
}

/// La ligne de gauche en cours, et les lignes de droite qui restent à essayer.
struct Courante {
    rangee: Rangee,
    candidates: Candidates,
    position: usize,
    accord: bool,
}

#[derive(Clone)]
enum Candidates {
    Toutes,
    Celles(Arc<[usize]>),
}

/// Les lignes de droite, et où trouver celles qui ont une valeur donnée.
struct Droite {
    rangees: Vec<Rangee>,
    /// Les variables partagées que toutes ces lignes renseignent, par rang dans `partagees`.
    pleines: Vec<usize>,
    /// Pour chaque choix de ces variables, les lignes par valeur. Un choix est un masque : les
    /// variables que la ligne de gauche renseigne.
    index: HashMap<u64, HashMap<HashKey, Arc<[usize]>>>,
}

/// La clé d'une ligne : ses valeurs dans `rangs`.
fn cle(rangee: &Rangee, rangs: impl Iterator<Item = usize>) -> HashKey {
    let mut valeurs: Vec<HashKey> = rangs.map(|r| HashKey::from_value(&rangee[r])).collect();
    match valeurs.len() {
        1 => valeurs.remove(0),
        _ => HashKey::Composite(valeurs),
    }
}

impl Droite {
    fn new(rangees: Vec<Rangee>, partagees: &[(usize, usize)]) -> Self {
        let pleines = (partagees.iter().enumerate())
            .filter(|(_, (_, droite))| rangees.iter().all(|r| !r[*droite].is_null()))
            .map(|(rang, _)| rang)
            // Un masque a 64 places ; les autres variables se comparent une à une.
            .take(64)
            .collect();
        Self {
            rangees,
            pleines,
            index: HashMap::new(),
        }
    }

    /// Les lignes qui peuvent s'accorder avec `gauche`.
    fn candidates(&mut self, gauche: &Rangee, partagees: &[(usize, usize)]) -> Candidates {
        let masque = (self.pleines.iter().enumerate())
            .filter(|(_, rang)| !gauche[partagees[**rang].0].is_null())
            .fold(0u64, |masque, (place, _)| masque | (1 << place));
        if masque == 0 {
            return Candidates::Toutes;
        }
        let choisies: Vec<(usize, usize)> = (self.pleines.iter().enumerate())
            .filter(|(place, _)| masque & (1 << place) != 0)
            .map(|(_, rang)| partagees[*rang])
            .collect();
        let index = self.index.entry(masque).or_insert_with(|| {
            let mut par_valeur: HashMap<HashKey, Vec<usize>> = HashMap::new();
            for (numero, rangee) in self.rangees.iter().enumerate() {
                let cle = cle(rangee, choisies.iter().map(|(_, droite)| *droite));
                par_valeur.entry(cle).or_default().push(numero);
            }
            (par_valeur.into_iter())
                .map(|(cle, numeros)| (cle, numeros.into()))
                .collect()
        });
        let cle = cle(gauche, choisies.iter().map(|(gauche, _)| *gauche));
        Candidates::Celles(index.get(&cle).map_or_else(|| Arc::new([]), Arc::clone))
    }
}

impl Jointure {
    /// Combien de colonnes elle rend.
    fn largeur(&self) -> usize {
        match self.garde {
            Garde::Accords | Garde::AccordsOuGauche => self.gauche.colonnes + self.ajoutees.len(),
            Garde::Gauche { .. } | Garde::GaucheMoinsDroite => self.gauche.colonnes,
        }
    }

    /// La ligne jointe, si les deux s'accordent.
    fn joindre(&self, gauche: &Rangee, droite: &Rangee) -> Option<Rangee> {
        let mut jointe = gauche.clone();
        let mut en_commun = false;
        for (a, b) in &self.partagees {
            match (jointe[*a].is_null(), droite[*b].is_null()) {
                (false, false) if jointe[*a] == droite[*b] => en_commun = true,
                (false, false) => return None,
                (true, _) => jointe[*a] = droite[*b].clone(),
                (false, true) => {}
            }
        }
        if self.garde == Garde::GaucheMoinsDroite && !en_commun {
            return None;
        }
        jointe.extend(self.ajoutees.iter().map(|rang| droite[*rang].clone()));
        let garde = |condition: &Expression| condition.garde(&colonne(&jointe));
        self.condition.as_ref().is_none_or(garde).then_some(jointe)
    }
}

impl Operator for Jointure {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let mut etat = std::mem::take(&mut self.etat);
        let droite = match &mut etat.droite {
            Some(droite) => droite,
            None => {
                let rangees = self.droite.toutes()?;
                etat.droite.insert(Droite::new(rangees, &self.partagees))
            }
        };
        let mut sortie = Sortie::new(self.largeur());
        let mut courante = etat.courante.take();
        let mut vigie = Vigie::new();
        while !sortie.est_pleine() {
            vigie.tick()?;
            let Some(en_cours) = &mut courante else {
                let Some(rangee) = self.gauche.suivante()? else {
                    break;
                };
                courante = Some(Courante {
                    candidates: droite.candidates(&rangee, &self.partagees),
                    rangee,
                    position: 0,
                    accord: false,
                });
                continue;
            };
            let candidate = match &en_cours.candidates {
                Candidates::Toutes => droite.rangees.get(en_cours.position),
                Candidates::Celles(numeros) => {
                    (numeros.get(en_cours.position)).map(|numero| &droite.rangees[*numero])
                }
            };
            en_cours.position += 1;
            let jointe = candidate.and_then(|droite| self.joindre(&en_cours.rangee, droite));
            en_cours.accord |= jointe.is_some();
            let rend_les_accords = matches!(self.garde, Garde::Accords | Garde::AccordsOuGauche);
            match jointe {
                Some(jointe) if rend_les_accords => {
                    sortie.ajouter(jointe);
                    continue;
                }
                // Un accord suffit à décider du sort de la ligne.
                Some(_) => {}
                None if candidate.is_some() => continue,
                None => {}
            }
            let finie = courante.take().expect("une ligne est en cours");
            let gardee = match self.garde {
                Garde::Accords => false,
                Garde::AccordsOuGauche | Garde::GaucheMoinsDroite => !finie.accord,
                Garde::Gauche { si_accord } => finie.accord == si_accord,
            };
            if gardee {
                let vides = std::iter::repeat_n(Value::Null, self.largeur() - finie.rangee.len());
                sortie.ajouter(finie.rangee.into_iter().chain(vides));
            }
        }
        etat.courante = courante;
        self.etat = etat;
        Ok(sortie.finir())
    }

    fn reset(&mut self) {
        self.gauche.reset();
        self.droite.reset();
        self.etat = Etat::default();
    }

    fn name(&self) -> &'static str {
        match self.garde {
            Garde::Accords => "RdfJoin",
            Garde::AccordsOuGauche => "RdfLeftJoin",
            Garde::Gauche { si_accord: true } => "RdfSemiJoin",
            Garde::Gauche { si_accord: false } => "RdfAntiJoin",
            Garde::GaucheMoinsDroite => "RdfMinus",
        }
    }
}

// ---------------------------------------------------------------------------
// Un tri
// ---------------------------------------------------------------------------

/// `ORDER BY` : l'ordre des termes de SPARQL, où un nombre se compare à un nombre.
pub(super) struct Tri {
    pub entree: Lecteur,
    /// Les clés, et si chacune descend.
    pub cles: Vec<(Expression, bool)>,
    pub triees: Option<std::vec::IntoIter<Rangee>>,
}

impl Tri {
    fn trier(&mut self) -> Result<std::vec::IntoIter<Rangee>, OperatorError> {
        let mut rangees: Vec<(Rangee, Rangee)> = (self.entree.toutes()?.into_iter())
            .map(|rangee| {
                let cles = (self.cles.iter())
                    .map(|(cle, _)| cle.valeur(&colonne(&rangee)).unwrap_or(Value::Null))
                    .collect();
                (cles, rangee)
            })
            .collect();
        rangees.sort_by(|(a, _), (b, _)| {
            (self.cles.iter().zip(a.iter().zip(b)))
                .map(|((_, descend), (a, b))| {
                    let ordre = Nature::de(a).ranger(Nature::de(b));
                    if *descend { ordre.reverse() } else { ordre }
                })
                .find(|ordre| ordre.is_ne())
                .unwrap_or(Ordering::Equal)
        });
        let rangees: Vec<Rangee> = rangees.into_iter().map(|(_, rangee)| rangee).collect();
        Ok(rangees.into_iter())
    }
}

impl Operator for Tri {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let mut triees = match self.triees.take() {
            Some(triees) => triees,
            None => self.trier()?,
        };
        let mut sortie = Sortie::new(self.entree.colonnes);
        (triees.by_ref().take(TAILLE_D_UN_LOT)).for_each(|rangee| sortie.ajouter(rangee));
        self.triees = Some(triees);
        Ok(sortie.finir())
    }

    fn reset(&mut self) {
        self.entree.reset();
        self.triees = None;
    }

    fn name(&self) -> &'static str {
        "RdfSort"
    }
}

// ---------------------------------------------------------------------------
// Un agrégat
// ---------------------------------------------------------------------------

/// Un calcul sur les lignes d'un groupe.
pub(super) struct Calcul {
    pub fonction: AggregateFunction,
    /// `None` : `COUNT(*)`.
    pub argument: Option<Expression>,
    pub distinct: bool,
    pub separateur: String,
}

/// `GROUP BY`, et les agrégats (SPARQL 1.1, section 11).
pub(super) struct Agregat {
    pub entree: Lecteur,
    pub cles: Vec<Expression>,
    pub calculs: Vec<Calcul>,
    /// Les colonnes que compare un `COUNT(DISTINCT *)`.
    pub visibles: Vec<usize>,
    pub groupes: Option<std::vec::IntoIter<Rangee>>,
}

#[derive(Default)]
struct Cumul {
    /// Les valeurs déjà comptées, sous un `DISTINCT`.
    vues: HashSet<HashKey>,
    compte: i64,
    somme: Option<Nombre>,
    /// Une valeur qui n'est pas un nombre, ou une somme trop grande.
    erreur: bool,
    /// Le plus petit, le plus grand, ou le premier.
    retenue: Option<Value>,
    texte: Option<String>,
}

impl Cumul {
    fn ajouter(&mut self, calcul: &Calcul, valeur: Value) {
        if calcul.distinct && !self.vues.insert(HashKey::from_value(&valeur)) {
            return;
        }
        self.compte += 1;
        match calcul.fonction {
            AggregateFunction::Sum | AggregateFunction::Avg => {
                let somme = self.somme.unwrap_or(Nombre::Entier(0));
                let ajoutee = (Nature::de(&valeur).en_nombre())
                    .and_then(|nombre| calculer(BinaryOp::Add, somme, nombre));
                self.erreur |= ajoutee.is_none();
                self.somme = ajoutee.or(self.somme);
            }
            AggregateFunction::Min | AggregateFunction::Max => {
                let voulu = match calcul.fonction {
                    AggregateFunction::Min => Ordering::Less,
                    _ => Ordering::Greater,
                };
                let passe_devant =
                    |retenue: &Value| Nature::de(&valeur).ranger(Nature::de(retenue)) == voulu;
                if self.retenue.as_ref().is_none_or(passe_devant) {
                    self.retenue = Some(valeur);
                }
            }
            AggregateFunction::Sample => {
                self.retenue.get_or_insert(valeur);
            }
            AggregateFunction::GroupConcat => {
                let ajoute = match en_terme(&valeur) {
                    Some(obrain_core::graph::rdf::Term::Literal(l)) => l.value().to_string(),
                    Some(obrain_core::graph::rdf::Term::Iri(iri)) => iri.as_str().to_string(),
                    _ => {
                        self.erreur = true;
                        return;
                    }
                };
                match &mut self.texte {
                    Some(texte) => {
                        texte.push_str(&calcul.separateur);
                        texte.push_str(&ajoute);
                    }
                    None => self.texte = Some(ajoute),
                }
            }
            _ => {}
        }
    }

    fn finir(self, fonction: AggregateFunction) -> Value {
        if self.erreur {
            return Value::Null;
        }
        let zero = Nombre::Entier(0);
        let resultat = match fonction {
            AggregateFunction::Count | AggregateFunction::CountNonNull => {
                Some(Value::Int64(self.compte))
            }
            AggregateFunction::Sum => Some(self.somme.unwrap_or(zero).en_valeur()),
            AggregateFunction::Avg => match self.somme {
                Some(somme) => calculer(BinaryOp::Div, somme, Nombre::Entier(self.compte))
                    .map(Nombre::en_valeur),
                None => Some(zero.en_valeur()),
            },
            AggregateFunction::GroupConcat => {
                let texte = self.texte.unwrap_or_default();
                Some(crate::query::rdf_valeur::litteral(&texte, None, None))
            }
            _ => self.retenue,
        };
        resultat.map_or(Value::Null, canonique)
    }
}

impl Agregat {
    fn grouper(&mut self) -> Result<std::vec::IntoIter<Rangee>, OperatorError> {
        let mut rangs: HashMap<HashKey, usize> = HashMap::new();
        let mut groupes: Vec<(Rangee, Vec<Cumul>)> = Vec::new();
        let cumuls = || self.calculs.iter().map(|_| Cumul::default()).collect();
        // Sans clé, les lignes forment un groupe, même s'il n'y en a aucune.
        if self.cles.is_empty() {
            groupes.push((Vec::new(), cumuls()));
        }
        while let Some(rangee) = self.entree.suivante()? {
            let ligne = colonne(&rangee);
            let numero = if self.cles.is_empty() {
                0
            } else {
                let cles: Rangee = (self.cles.iter())
                    .map(|cle| cle.valeur(&ligne).map_or(Value::Null, canonique))
                    .collect();
                *(rangs.entry(cle(&cles, 0..cles.len()))).or_insert_with(|| {
                    groupes.push((cles, cumuls()));
                    groupes.len() - 1
                })
            };
            for (calcul, cumul) in self.calculs.iter().zip(&mut groupes[numero].1) {
                let valeur = match &calcul.argument {
                    // Une variable sans valeur ne se compte pas, et ne s'ajoute pas.
                    Some(argument) => match argument.valeur(&ligne) {
                        Some(valeur) => canonique(valeur),
                        None => continue,
                    },
                    None if calcul.distinct => {
                        let visibles = self.visibles.iter().map(|rang| rangee[*rang].clone());
                        Value::List(visibles.collect::<Vec<_>>().into())
                    }
                    None => Value::Null,
                };
                cumul.ajouter(calcul, valeur);
            }
        }
        let lignes: Vec<Rangee> = (groupes.into_iter())
            .map(|(mut rangee, cumuls)| {
                let calculs = self.calculs.iter().zip(cumuls);
                rangee.extend(calculs.map(|(calcul, cumul)| cumul.finir(calcul.fonction)));
                rangee
            })
            .collect();
        Ok(lignes.into_iter())
    }
}

impl Operator for Agregat {
    fn next(&mut self) -> Result<Option<DataChunk>, OperatorError> {
        let mut groupes = match self.groupes.take() {
            Some(groupes) => groupes,
            None => self.grouper()?,
        };
        let mut sortie = Sortie::new(self.cles.len() + self.calculs.len());
        (groupes.by_ref().take(TAILLE_D_UN_LOT)).for_each(|rangee| sortie.ajouter(rangee));
        self.groupes = Some(groupes);
        Ok(sortie.finir())
    }

    fn reset(&mut self) {
        self.entree.reset();
        self.groupes = None;
    }

    fn name(&self) -> &'static str {
        "RdfAggregate"
    }
}
