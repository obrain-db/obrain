//! Jointure par sonde d'index correlee (index-seek join).
//!
//! Remplace le produit cartesien `NestedLoopJoin(Cross)` + filtre par ligne
//! pour les jointures de la forme `MATCH (a:A) MATCH (b:B {k: a.fk})` :
//! pour CHAQUE ligne externe, la cle `a.fk` est evaluee puis l'index de
//! propriete est sonde — O(|externe| x sondes) au lieu de
//! O(|externe| x |label(B)|) paires materialisees. Mesure en production
//! (mission perf DB, chantier #95) : 324 s pour une jointure
//! Evidence x Claim en produit cartesien.
//!
//! Semantique :
//! - cle NULL ou absente → ZERO ligne pour cette ligne externe (logique
//!   trivaluee : `b.k = NULL` est UNKNOWN, on ne sonde JAMAIS l'index
//!   avec Null) ;
//! - cle Bool | Int64 | String, ou Float64 ENTIER → sonde
//!   `find_nodes_by_property` (repli scan transparent integre cote store si
//!   l'index n'existe pas — on ne court-circuite PAS sur
//!   `has_property_index == false`). Cote store la cle d'index est canonique
//!   vis-a-vis de l'egalite : une sonde `Int64(5)` TROUVE un `Float64(5.0)`
//!   stocke, et une sonde `Float64(5.0)` trouve un `Int64(5)` ;
//! - autre type de cle (Float64 NON entier, temporel, liste…), ou propriete que
//!   le store n'indexe pas : il les chercherait par un balayage complet A CHAQUE
//!   ligne externe. On range alors les noeuds du label dans une table, une fois
//!   ([`TableDEgalite`]), et on y cherche avec la meme egalite ;
//! - la cle peut aussi designer le noeud par son identifiant : `id(b) = a.fk`,
//!   `id(b) IN a.fks` ([`CibleDeSonde::Identifiant`]). C'est la forme d'un traitement
//!   par lots (`UNWIND $ids AS i MATCH (n) WHERE id(n) = i`), qui relisait tous
//!   les noeuds pour CHAQUE identifiant : 15 ms chacun a 128 000 noeuds
//!   (obrain#189). Rien n'est cherche, il n'y a pas de repli ;
//! - chaque candidat est reverifie : label (`node_has_label`, test de bit
//!   O(1)) puis visibilite MVCC par ligne (`is_node_visible_versioned` /
//!   `is_node_visible_at_epoch` — pas d'amortissement possible, l'epoque
//!   de vue est fixe mais les transactions non).

use std::sync::Arc;

use obrain_common::types::{EpochId, LogicalType, NodeId, PropertyKey, TransactionId, Value};

use super::filter::ExpressionPredicate;
use super::table_d_egalite::TableDEgalite;
use super::{Operator, OperatorError, OperatorResult};
use crate::execution::DataChunk;
use crate::execution::chunk::DataChunkBuilder;
use crate::graph::GraphStore;

/// Vrai si le store sait chercher cette valeur PAR SON INDEX d'egalite :
/// Bool, Int64, String — et un Float64 EXACTEMENT egal a un entier, que la
/// cle canonique du substrat range avec cet entier
/// (`value_cmp::entier_egal_au_flottant`, la meme fonction des deux cotes).
///
/// Un Float64 non entier, lui, n'a pas de seau : le sonder couterait un
/// balayage complet par ligne externe, d'ou le chemin generique.
/// Une chaîne de plus de 256 octets est routée en COLONNE BLOB par le
/// substrat (`BLOB_COLUMN_THRESHOLD_BYTES`) et n'entre dans aucun index : la
/// sonder coûterait un balayage par ligne externe (revue 3, M2). Le seuil est
/// recopié ici parce que `obrain-core` ne dépend pas du substrat ; le test
/// `une_cle_flottante_entiere_se_sonde_par_l_index` le garde.
const SEUIL_CHAINE_SONDABLE: usize = 256;

fn is_index_probe_safe(v: &Value) -> bool {
    match v {
        Value::Bool(_) | Value::Int64(_) => true,
        Value::String(s) => s.len() <= SEUIL_CHAINE_SONDABLE,
        Value::Float64(f) => obrain_common::types::value_cmp::entier_egal_au_flottant(*f).is_some(),
        _ => false,
    }
}

/// Ce que la cle d'une sonde designe, du cote interne.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CibleDeSonde {
    /// Les noeuds dont cette propriete vaut la cle.
    Propriete(String),
    /// Le noeud dont la cle est l'identifiant.
    Identifiant,
    /// Les noeuds dont la cle, une liste, porte l'identifiant.
    IdentifiantDansUneListe,
}

/// Le noeud dont `id` rend une valeur egale a `cle`. Un flottant entier vaut cet entier ; un
/// identifiant n'est jamais negatif, ni d'un autre type.
fn noeud_designe(cle: &Value) -> Option<NodeId> {
    let entier = match cle {
        Value::Int64(entier) => *entier,
        Value::Float64(f) => obrain_common::types::value_cmp::entier_egal_au_flottant(*f)?,
        _ => return None,
    };
    u64::try_from(entier).ok().map(NodeId::new)
}

/// Les noeuds dont l'identifiant est dans la liste `cle`, chacun une fois.
fn noeuds_enumeres(cle: &Value) -> Vec<NodeId> {
    let Value::List(elements) = cle else {
        return Vec::new();
    };
    let mut vus = obrain_common::utils::hash::FxHashSet::default();
    (elements.iter().filter_map(noeud_designe))
        .filter(|noeud| vus.insert(*noeud))
        .collect()
}

/// La cle d'une ligne externe.
enum ValeurDeCle {
    /// Nulle ou absente : elle n'egale rien.
    Aucune,
    Une(Value),
    /// L'expression ne s'evalue pas (division par zero, propriete d'un entier). On ne sait donc
    /// pas chercher : le predicat, au-dessus, juge chaque noeud, et refuse la requete s'il en
    /// vient a evaluer cette cle. Rendre « aucun noeud » cachait la faute.
    Faute,
}

fn evaluer(cle: &ExpressionPredicate, chunk: &DataChunk, row: usize) -> ValeurDeCle {
    match cle.eval_at(chunk, row) {
        None | Some(Value::Null) if cle.take_eval_error().is_some() => ValeurDeCle::Faute,
        None | Some(Value::Null) => ValeurDeCle::Aucune,
        Some(valeur) => ValeurDeCle::Une(valeur),
    }
}

/// Jointure indexee correlee : `outer ⋈ (b:label) ON b.property = key_expr(ligne)`.
///
/// Modele d'execution calque sur `NestedLoopJoinOperator` (trait [`Operator`],
/// production par [`DataChunk`], schema de sortie = colonnes externes + Node),
/// mais le cote interne n'est jamais materialise : une sonde d'index par
/// ligne externe.
pub struct IndexSeekJoinOperator {
    /// Plan externe (le premier MATCH).
    outer: Box<dyn Operator>,
    /// Expression de cle, evaluee par ligne externe (colonnes externes seules).
    key_expr: ExpressionPredicate,
    /// Ce que la cle designe du cote interne.
    cible: CibleDeSonde,
    /// D'autres proprietes que la requete fixe sur le meme noeud, et leur valeur a chaque ligne.
    autres: Vec<(String, ExpressionPredicate)>,
    /// Ou chercher sans index du store.
    reserve: Reserve,
    /// Les noeuds de la reserve, ranges par leurs valeurs : `property`, puis `autres`.
    table: Option<TableDEgalite>,
    /// Combien de noeuds l'index a fait relire de trop, pour n'avoir que `property`.
    relus: u64,
    /// Label optionnel du cote interne (reverifie par candidat).
    label: Option<String>,
    /// Store pour les sondes d'index et les tests de visibilite.
    store: Arc<dyn GraphStore>,
    /// Epoque de vue MVCC.
    viewing_epoch: EpochId,
    /// Transaction courante (visibilite versionnee par ligne).
    transaction_id: Option<TransactionId>,
    /// Schema de sortie : types des colonnes externes + `LogicalType::Node`.
    output_schema: Vec<LogicalType>,

    // ---- Etat d'iteration ----
    /// Chunk externe en cours.
    current_outer_chunk: Option<DataChunk>,
    /// Indices selectionnes du chunk externe en cours.
    outer_rows: Vec<usize>,
    /// Position dans `outer_rows`.
    current_outer_pos: usize,
    /// Candidats internes de la ligne externe courante (deja label + MVCC).
    current_matches: Vec<NodeId>,
    /// Position dans `current_matches`.
    current_match_pos: usize,
}

/// Les noeuds parmi lesquels chercher quand l'index du store ne sert pas.
#[derive(Debug, Clone, Default)]
pub struct Reserve {
    /// L'index de la cle n'existe pas, et ne vaut pas ce qu'il coute.
    pub sans_index: bool,
    /// Des valeurs ecrites qui designent moins de noeuds que le label, par un index.
    pub parmi: Vec<(String, Value)>,
    /// Combien de noeuds cela fait, a peu pres.
    pub taille: u64,
}

impl IndexSeekJoinOperator {
    /// Cree la jointure indexee correlee.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        outer: Box<dyn Operator>,
        key_expr: ExpressionPredicate,
        cible: CibleDeSonde,
        label: Option<String>,
        store: Arc<dyn GraphStore>,
        viewing_epoch: EpochId,
        transaction_id: Option<TransactionId>,
        output_schema: Vec<LogicalType>,
    ) -> Self {
        Self {
            outer,
            key_expr,
            cible,
            autres: Vec::new(),
            reserve: Reserve::default(),
            table: None,
            relus: 0,
            label,
            store,
            viewing_epoch,
            transaction_id,
            output_schema,
            current_outer_chunk: None,
            outer_rows: Vec::new(),
            current_outer_pos: 0,
            current_matches: Vec::new(),
            current_match_pos: 0,
        }
    }

    /// Les autres egalites que la requete impose au meme noeud. Le predicat complet les
    /// reverifie au-dessus : elles ne servent qu'a en lire moins.
    #[must_use]
    pub fn avec_les_egalites(mut self, autres: Vec<(String, ExpressionPredicate)>) -> Self {
        self.autres = autres;
        self
    }

    /// Ou chercher quand l'index du store ne sert pas. Par defaut, dans tout le label.
    ///
    /// Ce qu'on y lit se garde d'un rejeu a l'autre : le plan ne doit rien ecrire de ce que
    /// cette clause lit, comme pour une liste de noeuds dressee a la planification.
    #[must_use]
    pub fn avec_la_reserve(mut self, reserve: Reserve) -> Self {
        self.reserve = reserve;
        self
    }

    /// Les noeuds dont `property` vaut `key`, et qui verifient les autres egalites si cela
    /// en designe moins.
    fn par_propriete(
        &mut self,
        property: &str,
        key: Value,
        chunk: &DataChunk,
        row: usize,
    ) -> Result<Vec<NodeId>, OperatorError> {
        // Quelques noeuds a relire coutent moins que de peser les autres cles.
        const PEU: u64 = 8;
        let par_index = !self.reserve.sans_index && is_index_probe_safe(&key);
        if par_index && self.table.is_none() {
            let peu = |n: u64| n <= PEU;
            if self.autres.is_empty()
                || (self.store.combien_par_index(property, &key)).is_some_and(peu)
            {
                return Ok(self.du_label(self.store.find_nodes_by_property(property, &key)));
            }
        }
        let mut valeurs = vec![key];
        for (_, valeur) in &self.autres {
            match evaluer(valeur, chunk, row) {
                ValeurDeCle::Aucune => return Ok(Vec::new()),
                ValeurDeCle::Faute => return self.toute_la_reserve(),
                ValeurDeCle::Une(valeur) => valeurs.push(valeur),
            }
        }
        if par_index && self.table.is_none() && !self.une_table_lirait_moins(property, &valeurs) {
            let noms = std::iter::once(property).chain(self.autres.iter().map(|(nom, _)| &**nom));
            let egalites: Vec<(&str, Value)> = (noms.zip(valeurs))
                .filter(|(_, valeur)| is_index_probe_safe(valeur))
                .collect();
            return Ok(self.du_label(self.store.find_nodes_by_properties(&egalites)));
        }
        if self.table.is_none() {
            self.table = Some(self.ranger(property)?);
        }
        Ok((self.table.as_ref()).map_or_else(Vec::new, |table| table.chercher(&valeurs)))
    }

    /// Les index du store designent-ils a chaque ligne tant de noeuds que les ranger tous, une
    /// fois, par toutes leurs cles en lirait moins ? Tout un projet porte le meme `project_id`.
    fn une_table_lirait_moins(&mut self, property: &str, valeurs: &[Value]) -> bool {
        let tenue = |nom: &str| self.store.has_property_index(nom);
        if self.autres.iter().all(|(nom, _)| tenue(nom)) {
            return false; // Le store part deja de la plus selective.
        }
        let noms = std::iter::once(property).chain(self.autres.iter().map(|(nom, _)| &**nom));
        let designes = (noms.zip(valeurs))
            .filter_map(|(nom, valeur)| self.store.combien_par_index(nom, valeur))
            .min();
        self.relus = self.relus.saturating_add(designes.unwrap_or(0));
        self.relus > self.reserve.taille
    }

    /// Les noeuds parmi lesquels chercher sans cle.
    fn toute_la_reserve(&self) -> Result<Vec<NodeId>, OperatorError> {
        super::verifier_annulation()?;
        let noeuds = if self.reserve.parmi.is_empty() {
            match &self.label {
                Some(label) => self.store.nodes_by_label(label),
                None => self.store.node_ids(),
            }
        } else {
            let egalites: Vec<(&str, Value)> = (self.reserve.parmi.iter())
                .map(|(nom, valeur)| (&**nom, valeur.clone()))
                .collect();
            self.du_label(self.store.find_nodes_by_properties(&egalites))
        };
        super::scan::compter_balayes(noeuds.len());
        Ok(noeuds)
    }

    /// Lit la reserve, une fois, et la range.
    fn ranger(&self, property: &str) -> Result<TableDEgalite, OperatorError> {
        const LOT: usize = 4096;
        let noeuds = self.toute_la_reserve()?;
        let cles: Vec<PropertyKey> = std::iter::once(property)
            .chain(self.autres.iter().map(|(nom, _)| &**nom))
            .map(PropertyKey::new)
            .collect();
        let mut table = TableDEgalite::default();
        for lot in noeuds.chunks(LOT) {
            super::verifier_annulation()?;
            let lire = |cle| match self.transaction_id {
                Some(transaction) => (self.store).get_node_property_batch_versioned(
                    lot,
                    cle,
                    self.viewing_epoch,
                    transaction,
                ),
                None => (self.store).get_node_property_batch_at_epoch(lot, cle, self.viewing_epoch),
            };
            let mut colonnes: Vec<_> = cles.iter().map(|cle| lire(cle).into_iter()).collect();
            for noeud in lot {
                let valeurs = colonnes.iter_mut().map(|c| c.next().flatten()).collect();
                table.ranger(*noeud, valeurs);
            }
        }
        Ok(table)
    }

    /// Ceux de `noeuds` qui portent le label : ni l'index ni un identifiant ne le
    /// disent. Un test de bit par candidat, jamais de balayage.
    fn du_label(&self, mut noeuds: Vec<NodeId>) -> Vec<NodeId> {
        if let Some(label) = &self.label {
            noeuds.retain(|&n| self.store.node_has_label(n, label).unwrap_or(false));
        }
        noeuds
    }

    /// Calcule les candidats internes pour une ligne externe.
    ///
    /// `key_expr` peut echouer seulement si le predicat au-dessus la reevalue ([`ValeurDeCle`]).
    /// Cle NULL/absente → vide (trivalue). Sinon sonde d'index (ou table
    /// des noeuds du label), puis reverification label + visibilite MVCC.
    fn matches_for_row(
        &mut self,
        chunk: &DataChunk,
        row: usize,
    ) -> Result<Vec<NodeId>, OperatorError> {
        let key = match evaluer(&self.key_expr, chunk, row) {
            ValeurDeCle::Aucune => return Ok(Vec::new()),
            ValeurDeCle::Faute => return self.toute_la_reserve(),
            ValeurDeCle::Une(valeur) => valeur,
        };

        let candidates = match &self.cible {
            CibleDeSonde::Identifiant => self.du_label(noeud_designe(&key).into_iter().collect()),
            CibleDeSonde::IdentifiantDansUneListe => self.du_label(noeuds_enumeres(&key)),
            CibleDeSonde::Propriete(property) => {
                let property = property.clone();
                self.par_propriete(&property, key, chunk, row)?
            }
        };

        // Visibilite MVCC : l'index peut porter des noeuds invisibles a
        // cette epoque / transaction — y compris les ecritures NON COMMITEES
        // d'une autre session (gql_13, vague 4a). Le filtre PAR LOT est le
        // MEME chemin que celui de `ScanOperator` : un seul verrou pour tous
        // les candidats, et la carte `en_attente_noeuds` consultee — la ou
        // les tests unitaires par candidat prenaient un verrou par noeud.
        let epoch = self.viewing_epoch;
        Ok(if let Some(tx) = self.transaction_id {
            self.store
                .filter_visible_node_ids_versioned(&candidates, epoch, tx)
        } else {
            self.store.filter_visible_node_ids(&candidates, epoch)
        })
    }

    /// Emet `(ligne externe ++ node)` dans le builder.
    fn produce_row(
        builder: &mut DataChunkBuilder,
        outer_chunk: &DataChunk,
        outer_row: usize,
        node: NodeId,
    ) {
        for col_idx in 0..outer_chunk.column_count() {
            if let (Some(src), Some(dst)) =
                (outer_chunk.column(col_idx), builder.column_mut(col_idx))
            {
                src.copy_row_to(outer_row, dst);
            }
        }
        let node_col = outer_chunk.column_count();
        if let Some(dst) = builder.column_mut(node_col) {
            dst.push_node_id(node);
        }
        builder.advance_row();
    }
}

impl Operator for IndexSeekJoinOperator {
    fn next(&mut self) -> OperatorResult {
        let mut builder = DataChunkBuilder::with_capacity(&self.output_schema, 2048);

        loop {
            super::verifier_annulation()?;
            // Charger un chunk externe si necessaire.
            if self.current_outer_chunk.is_none() {
                match self.outer.next()? {
                    Some(chunk) => {
                        self.outer_rows = chunk.selected_indices().collect();
                        self.current_outer_chunk = Some(chunk);
                        self.current_outer_pos = 0;
                        self.current_matches.clear();
                        self.current_match_pos = 0;
                    }
                    None => {
                        return if builder.row_count() > 0 {
                            Ok(Some(builder.finish()))
                        } else {
                            Ok(None)
                        };
                    }
                }
            }

            while self.current_outer_pos < self.outer_rows.len() {
                let outer_row = self.outer_rows[self.current_outer_pos];

                // Premiere visite de cette ligne externe : sonder.
                if self.current_match_pos == 0 && self.current_matches.is_empty() {
                    let chunk = self
                        .current_outer_chunk
                        .take()
                        .expect("chunk externe present : charge dans la boucle ci-dessus");
                    self.current_matches = self.matches_for_row(&chunk, outer_row)?;
                    self.current_outer_chunk = Some(chunk);
                }

                let outer_chunk = self
                    .current_outer_chunk
                    .as_ref()
                    .expect("chunk externe present : charge dans la boucle ci-dessus");

                while self.current_match_pos < self.current_matches.len() {
                    let node = self.current_matches[self.current_match_pos];
                    Self::produce_row(&mut builder, outer_chunk, outer_row, node);
                    self.current_match_pos += 1;

                    if builder.is_full() {
                        return Ok(Some(builder.finish()));
                    }
                }

                // Ligne externe epuisee.
                self.current_outer_pos += 1;
                self.current_matches.clear();
                self.current_match_pos = 0;
            }

            // Chunk externe epuise.
            self.current_outer_chunk = None;

            if builder.row_count() > 0 {
                return Ok(Some(builder.finish()));
            }
        }
    }

    fn reset(&mut self) {
        self.outer.reset();
        self.current_outer_chunk = None;
        self.outer_rows.clear();
        self.current_outer_pos = 0;
        self.current_matches.clear();
        self.current_match_pos = 0;
        // La table reste : ce plan n'ecrit rien de ce qu'elle a lu.
    }

    fn name(&self) -> &'static str {
        "IndexSeekJoin"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_identifiant_designe_un_noeud_ou_aucun() {
        for (cle, attendu) in [
            (Value::Int64(5), Some(5)),
            (Value::Int64(0), Some(0)),
            (Value::Float64(5.0), Some(5)),
            (Value::Float64(5.5), None),
            (Value::Float64(f64::NAN), None),
            (Value::Int64(-1), None),
            (Value::from("5"), None),
            (Value::Bool(true), None),
            (Value::Null, None),
            (Value::List(vec![Value::Int64(5)].into()), None),
        ] {
            assert_eq!(noeud_designe(&cle), attendu.map(NodeId::new), "{cle:?}");
        }
        let liste = Value::List(
            vec![
                Value::Int64(5),
                Value::Null,
                Value::from("6"),
                Value::Int64(7),
                Value::Float64(5.0),
            ]
            .into(),
        );
        assert_eq!(noeuds_enumeres(&liste), [NodeId::new(5), NodeId::new(7)]);
        assert_eq!(noeuds_enumeres(&Value::Int64(5)), Vec::new());
    }

    /// Une clé `Float64` ENTIÈRE se sonde par l'index, comme l'entier
    /// qu'elle égale ; un flottant non entier, NaN ou infini passe par le
    /// chemin générique (il n'a pas de seau d'index).
    #[test]
    fn une_cle_flottante_entiere_se_sonde_par_l_index() {
        assert!(is_index_probe_safe(&Value::Int64(5)));
        assert!(is_index_probe_safe(&Value::Bool(true)));
        assert!(is_index_probe_safe(&Value::String("x".into())));
        assert!(!is_index_probe_safe(&Value::String("x".repeat(300).into())));
        assert!(is_index_probe_safe(&Value::Float64(5.0)));
        assert!(is_index_probe_safe(&Value::Float64(-0.0)));
        assert!(!is_index_probe_safe(&Value::Float64(5.5)));
        assert!(!is_index_probe_safe(&Value::Float64(f64::NAN)));
        assert!(!is_index_probe_safe(&Value::Float64(f64::INFINITY)));
        assert!(!is_index_probe_safe(&Value::Float64(1.0e300)));
        assert!(!is_index_probe_safe(&Value::Null));
    }
}
