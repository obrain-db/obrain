//! `CALL obrain.composition.*` — la composition native (PR #416) exposée en
//! GQL.
//!
//! ── POURQUOI ICI, ET PAS UNE SECONDE FOIS ────────────────────────────────
//!
//! La construction canonique, la reconstruction de structure et la résolution
//! transitive existent déjà dans [`crate::composition`], éprouvées par neuf
//! fichiers de test. Ce module ne les RÉIMPLÉMENTE pas : il traduit des
//! arguments GQL en appels sur [`Composition`], et des `KnowledgeSpec` en
//! lignes. Un second algorithme de résolution serait une seconde vérité sur ce
//! qu'est une composition, et les deux divergeraient — c'est précisément le
//! défaut que le module natif évite en ne réimplémentant pas le graphe.
//!
//! ── POIGNÉE : AUCUNE ─────────────────────────────────────────────────────
//!
//! Les procédures lisent le graphe par [`crate::composition::GrapheComposition`],
//! que le store de la session (`Arc<dyn GraphStore>`) satisfait déjà. Il n'y a
//! donc pas de poignée à câbler de `ObrainDB` jusqu'au planificateur,
//! contrairement à `hybrid_search` (dont les index vivent hors du store). Le
//! corollaire est une LIMITE ASSUMÉE, pas un oubli : ces trois procédures ne
//! peuvent pas écrire, et aucune forme d'écriture (`construct`,
//! `abandon_incomplete`) n'est exposée ici. `construct` n'est ni atomique ni
//! sérialisé (état `complete` ≠ publication transactionnelle) : il demande un
//! cadrage propre avant d'être offert à un appelant public.
//!
//! ── FORMES ───────────────────────────────────────────────────────────────
//!
//! ```text
//! CALL obrain.composition.definition(node_id)
//!   YIELD kind, target, role, multiplicity, rel_type, src, dst,
//!         canonical_key, construction_state
//! CALL obrain.composition.resolve(node_id)
//!   YIELD participant
//! CALL obrain.composition.key(node_id)
//!   YIELD node_id, canonical_key, construction_state
//! CALL obrain.composition.list([limit, [offset]])
//!   YIELD node_id, canonical_key, construction_state
//! ```
//!
//! `definition` rend la DÉFINITION DIRECTE : une ligne par membre, une par
//! (cible, rôle) d'arête `child` avec sa multiplicité, une par (type, src, dst,
//! rôle) d'occurrence relationnelle avec la sienne. Aucune descente : les
//! participants des sous-connaissances n'y apparaissent pas.
//!
//! `resolve` rend la PROJECTION TRANSITIVE : l'ensemble des participants
//! feuilles, chaque nœud UNE fois (un diamant — même cible atteinte par deux
//! chemins — ne duplique pas la ligne).
//!
//! Les deux lectures sont DISTINCTES par construction ; un appelant qui veut
//! les deux fait deux appels, et ne peut pas confondre « ce que la composition
//! déclare » avec « ce qu'elle projette ».
//!
//! `key` nomme l'identité locale (clé structurelle + état de construction) sur
//! UNE ligne : c'est la voie lisible quand la définition est vide — une
//! connaissance sans membre, sans sous-connaissance et sans relation n'a aucune
//! ligne à rendre à `definition`, et son identité ne doit pas dépendre de son
//! contenu.
//!
//! `list` est PAGINÉ et BORNÉ par défaut : les LIGNES s'arrêtent à `limit`.
//! Le TRAVAIL n'est borné que par les backends qui savent énumérer par label
//! en s'arrêtant (voir le coût exact sur `execute_list`) — le défaut du trait
//! énumère tout puis tronque.
//!
//! ── DÉCOUVERTE ───────────────────────────────────────────────────────────
//!
//! `CALL obrain.procedures()` énumère le REGISTRE DES ALGORITHMES
//! (`BuiltinProcedures`), puis les familles écrites à la main qui s'y
//! déclarent. Cette famille s'y déclare ([`lignes_procedures`]) : les quatre
//! noms, leurs paramètres et leurs colonnes sortent donc de la même source que
//! le message d'erreur du planificateur (« Use CALL obrain.procedures() to
//! list available procedures »), et cette liste ne ment pas.
//!
//! Restent hors de cette liste, à ce SHA, les familles qui ne s'y déclarent
//! pas encore : `obrain.cognitive.*` et les procédures cognitives d'engramme.
//! C'est un défaut de DÉCOUVERTE, pas d'exécution : elles s'`CALL` très bien,
//! elles ne se listent pas. Le combler est un lot à part (une seule source
//! pour les six familles), pas une retouche de chaque module.
//!
//! ── ERREURS NOMMÉES : UN PRÉFIXE DE MESSAGE, PAS UN TYPE GQL ────────────
//!
//! Toute erreur de composition remonte avec le nom de sa variante en tête
//! (`Cycle (cycle de références: 1 -> 2 -> 1)`), via [`ResolveError::nom`] et
//! son `Display`, mais le porteur GQL est `Error::Internal(String)` : le nom
//! vit dans le TEXTE du message. Un appelant GQL lit donc un préfixe stable
//! (`Cycle`, `MissingReference`, `KeyDivergence`…), il ne reçoit pas de champ
//! typé — seul un appelant RUST de `Composition` obtient un `ResolveError`
//! sur lequel faire un `match`. La garantie offerte ici est : « le mot est
//! stable, il ouvre le message et il nomme la procédure » ; ce n'est pas
//! « le message est analysable sans convention ».
//!
//! ── PORTE `algos` ────────────────────────────────────────────────────────
//!
//! `CALL` n'est armé que par la feature `algos` du planificateur
//! (`plan_call_procedure`) : sans elle, tout `CALL` rend `CALL procedures
//! require the 'algos' feature`. Ce module n'y ajoute aucune condition.

use std::sync::Arc;

use obrain_adapters::plugins::AlgorithmResult;
use obrain_common::types::{NodeId, Value};
use obrain_common::utils::error::{Error, Result};
use obrain_core::graph::GraphStore;

use crate::composition::{Composition, LABEL_KNOWLEDGE, ResolveError};
use crate::query::plan::LogicalExpression;

/// Définition directe d'une connaissance.
pub const NOM_DEFINITION: &str = "obrain.composition.definition";
/// Projection transitive d'une connaissance (participants feuilles).
pub const NOM_RESOLVE: &str = "obrain.composition.resolve";
/// Inventaire des connaissances présentes dans le graphe.
pub const NOM_LIST: &str = "obrain.composition.list";
/// Identité locale d'une connaissance (clé structurelle + état de construction).
pub const NOM_KEY: &str = "obrain.composition.key";

/// Nombre de lignes de `list()` quand l'appelant n'en demande pas.
///
/// BORNÉ PAR DÉFAUT, et c'est le contrat : sans cette borne, un `CALL` sur une
/// base de production matérialiserait une ligne par connaissance avant que le
/// `LIMIT` de la requête englobante ne s'applique — le `LIMIT` d'une requête
/// ne remonte pas dans l'algorithme déjà exécuté. L'appelant qui veut tout
/// pagine explicitement (`list(limit, offset)`), et le dit.
pub const LISTE_LIMITE_DEFAUT: usize = 1000;

/// Colonnes de `definition`.
const COLONNES_DEFINITION: [&str; 9] = [
    "kind",
    "target",
    "role",
    "multiplicity",
    "rel_type",
    "src",
    "dst",
    "canonical_key",
    "construction_state",
];

/// Colonnes de `resolve`.
const COLONNES_RESOLVE: [&str; 1] = ["participant"];

/// Colonnes de `list` et de `key`.
const COLONNES_IDENTITE: [&str; 3] = ["node_id", "canonical_key", "construction_state"];

/// Exécute une procédure `obrain.composition.*` si le nom correspond.
///
/// `Ok(None)` si le nom n'est pas de cette famille — c'est ce qui permet au
/// planificateur de poursuivre sa chaîne de résolution sans que cette famille
/// ait à connaître les autres.
///
/// # Errors
///
/// Erreur explicite et NOMMÉE si un argument manque ou a le mauvais type, si
/// la connaissance n'existe pas, ou si la structure ne se résout pas (cycle,
/// référence absente, clé divergente — voir [`ResolveError`]).
pub fn try_execute_composition_procedure(
    resolved_name: &str,
    arguments: &[LogicalExpression],
    store: &Arc<dyn GraphStore>,
) -> Result<Option<AlgorithmResult>> {
    match resolved_name {
        NOM_DEFINITION | "composition.definition" => {
            Ok(Some(execute_definition(arguments, store)?))
        }
        NOM_RESOLVE | "composition.resolve" => Ok(Some(execute_resolve(arguments, store)?)),
        NOM_LIST | "composition.list" => Ok(Some(execute_list(arguments, store)?)),
        NOM_KEY | "composition.key" => Ok(Some(execute_key(arguments, store)?)),
        _ => Ok(None),
    }
}

/// L'identifiant d'une connaissance, seul argument admis.
///
/// ARITÉ EXACTE : un argument de trop est une ERREUR, jamais ignoré. Une
/// procédure qui accepterait `definition(1, 2)` en silence laisserait croire à
/// l'appelant que le second argument a été pris en compte.
fn arg_connaissance(arguments: &[LogicalExpression], nom: &str) -> Result<NodeId> {
    if arguments.len() > 1 {
        return Err(Error::Internal(format!(
            "{nom}(): takes exactly 1 argument (the node ID of a knowledge), got {}",
            arguments.len()
        )));
    }
    match arguments.first() {
        Some(LogicalExpression::Literal(Value::Int64(id))) if *id >= 0 => Ok(NodeId(*id as u64)),
        Some(_) => Err(Error::Internal(format!(
            "{nom}(): argument 0 (node ID) must be a non-negative integer; \
             got a value of another type"
        ))),
        None => Err(Error::Internal(format!(
            "{nom}(): requires 1 argument (the node ID of a knowledge)"
        ))),
    }
}

/// Un entier optionnel : absent → `defaut`, présent → valeur, autre → erreur.
fn arg_usize(
    arguments: &[LogicalExpression],
    position: usize,
    nom: &str,
    champ: &str,
    defaut: usize,
) -> Result<usize> {
    match arguments.get(position) {
        None => Ok(defaut),
        Some(LogicalExpression::Literal(Value::Int64(v))) => {
            // `try_from` et pas `as usize` : sur wasm32 `usize` fait 32 bits, et
            // une troncature silencieuse transformerait 4 294 967 296 en 0 —
            // c'est-à-dire « pas de borne » là où l'appelant en demandait une.
            usize::try_from(*v).map_err(|_| {
                Error::Internal(format!(
                    "{nom}(): argument {position} ({champ}) does not fit in a usize on this target"
                ))
            })
        }
        Some(_) => Err(Error::Internal(format!(
            "{nom}(): argument {position} ({champ}) must be a non-negative integer"
        ))),
    }
}

/// Traduit une erreur de composition en erreur de procédure NOMMÉE.
fn erreur_procedure(nom: &str, e: &ResolveError) -> Error {
    Error::Internal(format!("{nom}(): {e}"))
}

fn valeur_option(texte: Option<&str>) -> Value {
    match texte {
        Some(s) => Value::from(s),
        None => Value::Null,
    }
}

fn valeur_id(id: Option<NodeId>) -> Value {
    match id {
        Some(n) => Value::Int64(n.0 as i64),
        None => Value::Null,
    }
}

fn execute_definition(
    arguments: &[LogicalExpression],
    store: &Arc<dyn GraphStore>,
) -> Result<AlgorithmResult> {
    let id = arg_connaissance(arguments, NOM_DEFINITION)?;
    // `read_spec` est la lecture qui VALIDE : elle reconstruit la structure
    // depuis le graphe et refuse une clé persistée qui ne correspond pas
    // (`KeyDivergence`). C'est la seule définition qui fait autorité.
    let composition = Composition::new(&**store);
    let spec = composition
        .read_spec(id)
        .map_err(|e| erreur_procedure(NOM_DEFINITION, &e))?;
    let cle = composition.structural_key_of(id);
    let etat = composition.construction_state_of(id);

    let mut resultat = AlgorithmResult::new(
        COLONNES_DEFINITION
            .iter()
            .map(|c| (*c).to_string())
            .collect(),
    );

    for membre in &spec.members {
        resultat.add_row(vec![
            Value::from("member"),
            valeur_id(Some(*membre)),
            Value::Null,
            Value::Int64(1),
            Value::Null,
            Value::Null,
            Value::Null,
            valeur_option(cle.as_deref()),
            valeur_option(etat.as_deref()),
        ]);
    }
    for (enfant, multiplicite) in &spec.children {
        resultat.add_row(vec![
            Value::from("child"),
            valeur_id(Some(enfant.target)),
            valeur_option(enfant.role.as_deref()),
            Value::Int64(*multiplicite as i64),
            Value::Null,
            Value::Null,
            Value::Null,
            valeur_option(cle.as_deref()),
            valeur_option(etat.as_deref()),
        ]);
    }
    for (relation, multiplicite) in &spec.relations {
        resultat.add_row(vec![
            Value::from("relation"),
            Value::Null,
            valeur_option(relation.role.as_deref()),
            Value::Int64(*multiplicite as i64),
            Value::from(relation.rel_type.as_str()),
            valeur_id(Some(relation.src)),
            valeur_id(Some(relation.dst)),
            valeur_option(cle.as_deref()),
            valeur_option(etat.as_deref()),
        ]);
    }
    Ok(resultat)
}

fn execute_resolve(
    arguments: &[LogicalExpression],
    store: &Arc<dyn GraphStore>,
) -> Result<AlgorithmResult> {
    let id = arg_connaissance(arguments, NOM_RESOLVE)?;
    let composition = Composition::new(&**store);
    let participants = composition
        .resolve(id)
        .map_err(|e| erreur_procedure(NOM_RESOLVE, &e))?;

    let mut resultat =
        AlgorithmResult::new(COLONNES_RESOLVE.iter().map(|c| (*c).to_string()).collect());
    for participant in participants {
        resultat.add_row(vec![Value::Int64(participant.0 as i64)]);
    }
    Ok(resultat)
}

/// Identité locale d'une connaissance : sa clé structurelle et son état de
/// construction, une ligne. C'est la voie CLAIRE pour lire l'identité d'une
/// connaissance dont la définition est VIDE (aucun membre, aucune
/// sous-connaissance, aucune relation) — `definition` n'aurait alors aucune
/// ligne à rendre, et l'identité ne doit pas dépendre du contenu.
///
/// La structure est VALIDÉE (`read_spec`) avant d'être nommée : annoncer une
/// clé structurelle pour un graphe dont la structure ne la confirme pas serait
/// exactement le mensonge que `KeyDivergence` existe pour empêcher.
fn execute_key(
    arguments: &[LogicalExpression],
    store: &Arc<dyn GraphStore>,
) -> Result<AlgorithmResult> {
    let id = arg_connaissance(arguments, NOM_KEY)?;
    let composition = Composition::new(&**store);
    composition
        .read_spec(id)
        .map_err(|e| erreur_procedure(NOM_KEY, &e))?;
    let cle = composition.structural_key_of(id);
    let etat = composition.construction_state_of(id);
    let mut resultat =
        AlgorithmResult::new(COLONNES_IDENTITE.iter().map(|c| (*c).to_string()).collect());
    resultat.add_row(vec![
        Value::Int64(id.0 as i64),
        valeur_option(cle.as_deref()),
        valeur_option(etat.as_deref()),
    ]);
    Ok(resultat)
}

/// `list([limit, [offset]])` — inventaire PAGINÉ des connaissances.
///
/// ── BORNE EXPLICITE, PAS UN `LIMIT` DÉCORATIF ────────────────────────────
///
/// Les lignes rendues s'arrêtent à `limit` (défaut [`LISTE_LIMITE_DEFAUT`]) :
/// la procédure cesse de collecter dès qu'elle les a, elle ne matérialise donc
/// jamais « tout l'inventaire puis on coupe ». Un `LIMIT` écrit après le `CALL`
/// ne bornerait RIEN — le résultat de la procédure est calculé à la
/// planification, avant que le `LIMIT` de la requête englobante n'agisse.
///
/// ── COÛT RÉEL, PAR BACKEND (mesuré par lecture du trait et des impls) ────
///
/// Le parcours passe par `GraphStore::nodes_by_label_capped(label, offset +
/// limit)`. Ce que cela coûte dépend ENTIÈREMENT du backend, et il faut le
/// dire au lieu de promettre une borne :
///
/// - `SubstrateStore` SURCHARGE la méthode : elle lit l'index de labels quand
///   il est actif, sinon elle balaie les slots en s'arrêtant au plafond. En
///   lecture seule ou en écriture partagée l'index de labels est INACTIF : le
///   coût redevient un balayage de slots O(slots) jusqu'à `offset + limit`
///   porteurs trouvés.
/// - tout wrapper qui ne surcharge pas (c'est le cas d'un store de graphe
///   nommé, `WalGraphStore`) tombe sur le DÉFAUT du trait
///   (`obrain-core/src/graph/traits.rs`, « delegate to `nodes_by_label` then
///   truncate ») : énumération COMPLÈTE puis troncature. La borne porte alors
///   sur les LIGNES, pas sur le travail.
/// - `nodes_by_label` n'a pas de défaut : un backend qui ne l'implémente pas
///   ne compile pas, donc « liste vide silencieuse » n'existe pas.
///
/// Coût propre à la procédure, une fois l'énumération faite : O(m log m) de tri
/// pour m ≤ offset + limit identifiants retenus, plus O(1) lecture de clé et
/// d'état par ligne rendue. Jamais un tri de tous les nœuds du graphe.
///
/// ── ORDRE ET PAGINATION ─────────────────────────────────────────────────
///
/// Le tri est appliqué AUX SEULS identifiants retenus : il rend chaque page
/// croissante, il ne réordonne pas une énumération partielle. L'union des pages
/// ne peut donc être exacte (sans recouvrement ni trou) que si le préfixe rendu
/// par le backend est STABLE et croissant. C'est vrai sur la surface livrée :
/// `SubstrateStore` rend l'ordre des slots (= identifiants croissants), et le
/// témoin `list_est_borne_par_defaut_et_se_pagine` vérifie l'union des pages
/// sur cette surface. Sur un backend dont l'énumération par label n'est pas
/// ordonnée, `list` reste exact page par page, mais la pagination n'est pas
/// garantie : ce n'est pas un contrat du trait, et la parade (énumération
/// complète puis tri) coûterait exactement le O(N) qu'on refuse ici.
///
/// AUCUN index accessoire n'est ajouté : un index secondaire serait une
/// seconde structure à tenir d'accord avec le graphe.
///
/// ── PORTÉE ──────────────────────────────────────────────────────────────
///
/// Le graphe lu est celui du STORE DE LA SESSION (`Arc<dyn GraphStore>` du
/// planificateur), donc le graphe ACTIF de la session : une session positionnée
/// sur un graphe nommé n'inventorie que ce graphe. Aucun saut vers un store
/// global, aucun registre non filtré.
fn execute_list(
    arguments: &[LogicalExpression],
    store: &Arc<dyn GraphStore>,
) -> Result<AlgorithmResult> {
    if arguments.len() > 2 {
        return Err(Error::Internal(format!(
            "{NOM_LIST}(): takes at most 2 arguments (limit, offset), got {}",
            arguments.len()
        )));
    }
    let limite = arg_usize(arguments, 0, NOM_LIST, "limit", LISTE_LIMITE_DEFAUT)?;
    let decalage = arg_usize(arguments, 1, NOM_LIST, "offset", 0)?;

    let mut resultat =
        AlgorithmResult::new(COLONNES_IDENTITE.iter().map(|c| (*c).to_string()).collect());
    if limite == 0 {
        return Ok(resultat);
    }
    // `offset + limit` porteurs au plus : la borne porte sur le TRAVAIL, pas
    // seulement sur l'affichage. `saturating_add` : un offset démesuré vaut
    // « tout », pas un débordement.
    let plafond = decalage.saturating_add(limite);
    let mut ids = store.nodes_by_label_capped(LABEL_KNOWLEDGE, plafond);
    // L'ordre du backend n'est pas le contrat de cette procédure : on trie les
    // quelques identifiants retenus pour que la pagination soit reproductible.
    ids.sort_unstable();
    let composition = Composition::new(&**store);
    for id in ids.into_iter().skip(decalage).take(limite) {
        let cle = composition.structural_key_of(id);
        let etat = composition.construction_state_of(id);
        resultat.add_row(vec![
            Value::Int64(id.0 as i64),
            valeur_option(cle.as_deref()),
            valeur_option(etat.as_deref()),
        ]);
    }
    Ok(resultat)
}

/// Les lignes de `obrain.procedures()` pour les quatre procédures.
///
/// `obrain.procedures()` ÉNUMÈRE le registre des algorithmes, puis les
/// familles écrites à la main qui s'y déclarent (`ligne_procedures` /
/// `lignes_procedures`). La composition s'y déclare ici : sans cette fonction,
/// `CALL obrain.procedures()` tairait quatre noms que `CALL` accepte, et le
/// message « Use CALL obrain.procedures() to list available procedures »
/// enverrait l'appelant vers une liste fausse.
#[must_use]
pub fn lignes_procedures() -> Vec<Vec<Value>> {
    let colonnes_definition = COLONNES_DEFINITION.join(", ");
    let colonnes_resolve = COLONNES_RESOLVE.join(", ");
    let colonnes_identite = COLONNES_IDENTITE.join(", ");
    vec![
        vec![
            Value::from(NOM_DEFINITION),
            Value::from(
                "Composition: DIRECT definition of a knowledge — one row per member, per \
                 (child target, role) with its multiplicity, per oriented relation occurrence \
                 (type, src, dst, role) with its multiplicity. Does NOT descend into                  sub-knowledges; use obrain.composition.resolve for the transitive projection",
            ),
            Value::from("node_id (Int64)"),
            Value::from(colonnes_definition.as_str()),
        ],
        vec![
            Value::from(NOM_RESOLVE),
            Value::from(
                "Composition: TRANSITIVE projection of a knowledge — its leaf participants, \
                 each node once (a diamond reached by two paths is not duplicated; a cycle is \
                 refused with the named error Cycle)",
            ),
            Value::from("node_id (Int64)"),
            Value::from(colonnes_resolve.as_str()),
        ],
        vec![
            Value::from(NOM_KEY),
            Value::from(
                "Composition: local identity of a knowledge — its canonical structural key and \
                 construction state, one row. The readable path when the definition is empty",
            ),
            Value::from("node_id (Int64)"),
            Value::from(colonnes_identite.as_str()),
        ],
        vec![
            Value::from(NOM_LIST),
            Value::from(
                "Composition: PAGED inventory of the knowledge nodes of the session's active \
                 graph, by ascending node id",
            ),
            Value::from("limit (Int64, default 1000), offset (Int64, default 0)"),
            Value::from(colonnes_identite.as_str()),
        ],
    ]
}
