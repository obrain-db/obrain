//! La composition native (PR #416) vue par GQL : `CALL obrain.composition.*`.
//!
//! Ce fichier ne teste PAS la composition — elle est déjà éprouvée par
//! `composition_primitive.rs`, `composition_recursive.rs`, `composition_occurrence.rs`
//! et six autres. Il teste le RACCORD : que la définition directe et la
//! projection transitive soient atteignables depuis une requête GQL, avec des
//! PARAMÈTRES, et que le résultat porte exactement ce que le contrat natif
//! promet — rôles, multiplicités, identité locale, erreurs nommées.
//!
//! Gaté sur `algos` : c'est cette feature qui arme `CALL` dans le
//! planificateur (`CALL procedures require the 'algos' feature` sinon). Ce
//! n'est pas une limite de la composition, c'est le contrat du planificateur,
//! le même que pour `spatial`, `hybrid_search` et le cognitif.
//!
//! Lancer : `cargo test -p obrain-engine --features algos --test composition_gql`

#![cfg(feature = "algos")]

use std::collections::{BTreeMap, BTreeSet, HashMap};

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use obrain_engine::composition::{ChildRef, Composition, KnowledgeSpec, Relation};

// ── Outillage ────────────────────────────────────────────────────────────

fn spec_vide() -> KnowledgeSpec {
    KnowledgeSpec {
        members: BTreeSet::new(),
        children: BTreeMap::new(),
        relations: BTreeMap::new(),
    }
}

fn spec(
    members: &[NodeId],
    children: &[(NodeId, Option<&str>, usize)],
    relations: &[(Relation, usize)],
) -> KnowledgeSpec {
    KnowledgeSpec {
        members: members.iter().copied().collect(),
        children: children
            .iter()
            .map(|&(target, role, n)| {
                (
                    ChildRef {
                        target,
                        role: role.map(|s| s.to_string()),
                    },
                    n,
                )
            })
            .collect(),
        relations: relations.iter().cloned().collect(),
    }
}

fn rel(rel_type: &str, src: NodeId, dst: NodeId, role: Option<&str>) -> Relation {
    Relation {
        rel_type: rel_type.to_string(),
        src,
        dst,
        role: role.map(|s| s.to_string()),
    }
}

/// Une ligne de `CALL obrain.composition.definition(...)`, par NOM de colonne :
/// le test ne dépend pas de l'ordre de projection.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Definition {
    kind: String,
    target: Option<i64>,
    role: Option<String>,
    multiplicity: i64,
    rel_type: Option<String>,
    src: Option<i64>,
    dst: Option<i64>,
    canonical_key: Option<String>,
    construction_state: Option<String>,
}

fn lire_definitions(db: &ObrainDB, id: NodeId) -> Vec<Definition> {
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(id.0 as i64));
    let r = db
        .execute_with_params(
            "CALL obrain.composition.definition($id) \
             YIELD kind, target, role, multiplicity, rel_type, src, dst, \
                   canonical_key, construction_state \
             RETURN kind, target, role, multiplicity, rel_type, src, dst, \
                    canonical_key, construction_state",
            params,
        )
        .expect("obrain.composition.definition($id) doit être connue et répondre");
    let index: HashMap<&str, usize> = r
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.as_str(), i))
        .collect();
    let get = |ligne: &Vec<Value>, col: &str| -> Value {
        ligne
            .get(
                *index
                    .get(col)
                    .unwrap_or_else(|| panic!("colonne {col} absente")),
            )
            .cloned()
            .unwrap_or(Value::Null)
    };
    r.rows
        .iter()
        .map(|ligne| Definition {
            kind: get(ligne, "kind").as_str().unwrap_or_default().to_string(),
            target: get(ligne, "target").as_int64(),
            role: get(ligne, "role").as_str().map(str::to_string),
            multiplicity: get(ligne, "multiplicity").as_int64().unwrap_or(-1),
            rel_type: get(ligne, "rel_type").as_str().map(str::to_string),
            src: get(ligne, "src").as_int64(),
            dst: get(ligne, "dst").as_int64(),
            canonical_key: get(ligne, "canonical_key").as_str().map(str::to_string),
            construction_state: get(ligne, "construction_state")
                .as_str()
                .map(str::to_string),
        })
        .collect()
}

fn lire_resolution(db: &ObrainDB, id: NodeId) -> BTreeSet<NodeId> {
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(id.0 as i64));
    let r = db
        .execute_with_params(
            "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
            params,
        )
        .expect("obrain.composition.resolve($id) doit être connue et répondre");
    r.rows
        .iter()
        .filter_map(|l| l.first().and_then(Value::as_int64))
        .map(|n| NodeId(n as u64))
        .collect()
}

/// Le message d'erreur d'un `CALL` de composition qui DOIT échouer.
fn erreur_definition(db: &ObrainDB, requete: &str, params: HashMap<String, Value>) -> String {
    match db.execute_with_params(requete, params) {
        Ok(r) => panic!(
            "la requête devait échouer, elle a rendu {} ligne(s) : {:?}",
            r.rows.len(),
            r.rows
        ),
        Err(e) => e.to_string(),
    }
}

fn noeud(db: &ObrainDB, label: &str, nom: &str) -> NodeId {
    db.create_node_with_props(&[label], [("nom", Value::from(nom))])
}

// ── 1. Diamant : définition directe ≠ projection transitive ──────────────

#[test]
fn diamant_definition_directe_et_projection_transitive_sont_distinctes() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);

    let a1 = noeud(&db, "feuille", "a1");
    let a2 = noeud(&db, "feuille", "a2");
    let racine = noeud(&db, "feuille", "racine");

    // Deux sous-connaissances disjointes.
    let ka = comp.construct(&spec(&[a1], &[], &[])).unwrap();
    let kb = comp.construct(&spec(&[a2], &[], &[])).unwrap();
    // La connaissance K référence ka sous DEUX rôles distincts, et kb une fois.
    // C'est le diamant : `ka` est atteint par deux chemins, sans être un cycle.
    let k = comp
        .construct(&spec(
            &[racine],
            &[
                (ka, Some("gauche"), 1),
                (ka, Some("droite"), 1),
                (kb, None, 1),
            ],
            &[],
        ))
        .unwrap();

    // ── Définition DIRECTE : ce que K déclare, et rien de plus.
    let lignes = lire_definitions(&db, k);
    assert_eq!(
        lignes.len(),
        4,
        "1 membre + 3 références d'enfants ; les feuilles des sous-connaissances \
         n'ont rien à faire dans la définition directe : {lignes:?}"
    );
    let membres: Vec<_> = lignes.iter().filter(|l| l.kind == "member").collect();
    assert_eq!(membres.len(), 1);
    assert_eq!(membres[0].target, Some(racine.0 as i64));
    assert_eq!(membres[0].multiplicity, 1);

    let enfants: Vec<_> = lignes.iter().filter(|l| l.kind == "child").collect();
    assert_eq!(enfants.len(), 3, "trois références d'enfants : {enfants:?}");
    let roles: Vec<Option<&str>> = enfants.iter().map(|e| e.role.as_deref()).collect();
    assert!(
        roles.contains(&Some("gauche")) && roles.contains(&Some("droite")),
        "les deux rôles de `ka` sont distincts dans la définition : {roles:?}"
    );
    assert!(
        enfants.iter().all(|e| e.multiplicity == 1),
        "chaque (cible, rôle) est une occurrence unique : {enfants:?}"
    );
    assert!(
        enfants
            .iter()
            .all(|e| e.target == Some(ka.0 as i64) || e.target == Some(kb.0 as i64)),
        "la définition directe ne descend pas : {enfants:?}"
    );
    // La clé et l'état accompagnent chaque ligne : identité locale lisible.
    let cle = lignes[0]
        .canonical_key
        .clone()
        .expect("canonical_key présente sur chaque ligne");
    assert_eq!(Some(cle.as_str()), comp.structural_key_of(k).as_deref());
    assert!(
        lignes
            .iter()
            .all(|l| l.construction_state.as_deref() == Some("complete")),
        "la construction est allée à son terme : {lignes:?}"
    );

    // ── Projection TRANSITIVE : les feuilles, chacune UNE fois.
    let projection = lire_resolution(&db, k);
    assert_eq!(
        projection,
        [racine, a1, a2].into_iter().collect::<BTreeSet<_>>(),
        "resolve aplatit ka ET kb jusqu'à leurs membres ; `a1` n'apparaît \
         qu'une fois bien que ka soit référencé deux fois (diamant, pas cycle)"
    );

    db.close().unwrap();
}

// ── 2. Rôles et multiplicités : identité d'occurrence ────────────────────

#[test]
fn roles_distincts_et_multiplicites_sont_preserves_et_distinguent_l_identite() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);

    let feuille = noeud(&db, "feuille", "cible");
    // Une arête `child` vise une CONNAISSANCE : `read_spec` refuse une cible
    // qui n'a pas le label `structure` (`NotKnowledge`).
    let cible = comp.construct(&spec(&[feuille], &[], &[])).unwrap();

    // Deux rôles sur la même cible = deux occurrences distinctes.
    let deux_roles = comp
        .construct(&spec(
            &[],
            &[(cible, Some("sujet"), 1), (cible, Some("objet"), 1)],
            &[],
        ))
        .unwrap();
    // Même rôle deux fois = une occurrence de multiplicité 2.
    let meme_role = comp
        .construct(&spec(&[], &[(cible, Some("sujet"), 2)], &[]))
        .unwrap();

    assert_ne!(
        deux_roles, meme_role,
        "deux définitions d'occurrences différentes ne doivent pas fusionner"
    );

    let lignes = lire_definitions(&db, deux_roles);
    let enfants: Vec<(Option<String>, i64)> = lignes
        .iter()
        .filter(|l| l.kind == "child")
        .map(|l| (l.role.clone(), l.multiplicity))
        .collect();
    assert_eq!(enfants.len(), 2, "deux lignes, une par rôle : {enfants:?}");
    assert_eq!(
        enfants,
        vec![
            (Some("objet".to_string()), 1),
            (Some("sujet".to_string()), 1)
        ],
        "rôles préservés, multiplicité 1 chacun (le spec trie par ordre canonique)"
    );

    let lignes = lire_definitions(&db, meme_role);
    let enfants: Vec<(Option<String>, i64)> = lignes
        .iter()
        .filter(|l| l.kind == "child")
        .map(|l| (l.role.clone(), l.multiplicity))
        .collect();
    assert_eq!(
        enfants,
        vec![(Some("sujet".to_string()), 2)],
        "deux occurrences identiques se comptent, elles ne se dupliquent pas en lignes"
    );

    db.close().unwrap();
}

// ── 3. Relations orientées : reprises comme occurrences ──────────────────

#[test]
fn relations_orientes_sont_exposees_avec_leur_direction_et_leur_role() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);

    let x = noeud(&db, "feuille", "x");
    let y = noeud(&db, "feuille", "y");
    // Même paire dans les DEUX sens : la direction fait partie de l'identité.
    let k = comp
        .construct(&spec(
            &[],
            &[],
            &[
                (rel("appelle", x, y, Some("matin")), 2),
                (rel("appelle", y, x, None), 1),
            ],
        ))
        .unwrap();

    let mut relations: Vec<Definition> = lire_definitions(&db, k)
        .into_iter()
        .filter(|l| l.kind == "relation")
        .collect();
    assert_eq!(
        relations.len(),
        2,
        "x→y et y→x sont deux occurrences : {relations:?}"
    );
    relations.sort_by_key(|r| (r.src, r.dst));

    let xy = relations
        .iter()
        .find(|r| r.src == Some(x.0 as i64) && r.dst == Some(y.0 as i64))
        .expect("x→y présente");
    assert_eq!(xy.rel_type.as_deref(), Some("appelle"));
    assert_eq!(xy.role.as_deref(), Some("matin"));
    assert_eq!(xy.multiplicity, 2, "deux occurrences identiques comptées");

    let yx = relations
        .iter()
        .find(|r| r.src == Some(y.0 as i64) && r.dst == Some(x.0 as i64))
        .expect("y→x présente : la direction n'est pas perdue");
    assert_eq!(yx.multiplicity, 1);
    assert_eq!(
        yx.role, None,
        "None ≠ Some(\"\") : le rôle absent reste absent"
    );

    db.close().unwrap();
}

// ── 4. Identité partagée, après fermeture et réouverture ─────────────────

#[test]
fn identite_partagee_apres_fermeture_et_reouverture() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");

    let (k, feuille, cle) = {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        let comp = Composition::new(&db);
        let feuille = noeud(&db, "feuille", "unique");
        let s = spec(&[feuille], &[], &[]);
        let k = comp.construct(&s).unwrap();
        // Deuxième construction de la MÊME définition : même nœud, pas un doublon.
        let encore = comp.construct(&s).unwrap();
        assert_eq!(
            encore, k,
            "la clé structurelle est l'identité de définition"
        );
        let cle = comp.structural_key_of(k).expect("clé persistée");
        db.close().unwrap();
        (k, feuille, cle)
    };

    // ── Réouverture : le nœud garde son id, sa clé et sa projection.
    let db = ObrainDB::open_substrate(&chemin).unwrap();
    let comp = Composition::new(&db);
    assert_eq!(
        comp.structural_key_of(k).as_deref(),
        Some(cle.as_str()),
        "la clé structurelle survit à la fermeture"
    );
    // GQL retrouve la MÊME identité locale que l'API native.
    let lignes = lire_definitions(&db, k);
    assert!(
        !lignes.is_empty(),
        "la définition est relue après réouverture"
    );
    assert_eq!(
        lignes[0].canonical_key.as_deref(),
        Some(cle.as_str()),
        "GQL et API native lisent la même clé"
    );
    assert_eq!(
        lire_resolution(&db, k),
        [feuille].into_iter().collect::<BTreeSet<_>>(),
        "la projection est identique après réouverture"
    );

    // Et une reconstruction de la même définition retrouve encore le même nœud.
    let s = spec(&[feuille], &[], &[]);
    assert_eq!(
        comp.construct(&s).unwrap(),
        k,
        "aucune duplication à la réouverture"
    );

    // `list()` nomme bien cette connaissance, avec sa clé et son état.
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(k.0 as i64));
    let r = db
        .execute_with_params(
            "CALL obrain.composition.list() YIELD node_id, canonical_key, construction_state \
             RETURN node_id, canonical_key, construction_state",
            params,
        )
        .expect("obrain.composition.list() doit être connue et répondre");
    let trouvee = r.rows.iter().find(|l| {
        l.first()
            .and_then(Value::as_int64)
            .is_some_and(|n| n == k.0 as i64)
    });
    let ligne = trouvee.unwrap_or_else(|| panic!("K absente de list() : {:?}", r.rows));
    assert_eq!(
        ligne.get(1).and_then(Value::as_str),
        Some(cle.as_str()),
        "list() rend la même clé"
    );
    assert_eq!(
        ligne.get(2).and_then(Value::as_str),
        Some("complete"),
        "list() rend l'état de construction"
    );

    db.close().unwrap();
}

// ── 5. Erreurs nommées : cycle, référence absente, cible inconnue ────────

#[test]
fn cycle_et_reference_absente_sont_des_erreurs_nommees() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();

    // Cycle direct K1 -> K2 -> K1, sans passer par `construct` (qui ne crée pas
    // de cycle de lui-même : la référence doit exister avant).
    let k1 = db.create_node(&["structure"]);
    let k2 = db.create_node(&["structure"]);
    db.create_edge(k1, k2, "child");
    db.create_edge(k2, k1, "child");

    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(k1.0 as i64));
    let message = erreur_definition(
        &db,
        "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
        params,
    );
    assert!(
        message.contains("Cycle"),
        "un cycle doit être NOMMÉ, pas noyé dans « erreur interne » : {message}"
    );
    assert!(
        message.contains("obrain.composition.resolve"),
        "le message nomme la procédure : {message}"
    );

    // Référence absente : une arête `child` vers un nœud qui n'existe pas.
    let k3 = db.create_node(&["structure"]);
    db.create_edge(k3, NodeId(9_000_001), "child");
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(k3.0 as i64));
    let message = erreur_definition(
        &db,
        "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
        params,
    );
    assert!(
        message.contains("MissingReference"),
        "une référence absente est NOMMÉE : {message}"
    );

    // Racine inconnue.
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(9_000_002));
    let message = erreur_definition(
        &db,
        "CALL obrain.composition.definition($id) YIELD kind RETURN kind",
        params,
    );
    assert!(
        message.contains("RootMissing"),
        "une racine inconnue est NOMMÉE : {message}"
    );

    // Cible existante mais qui n'est pas une connaissance.
    let ordinaire = noeud(&db, "note", "pas une structure");
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(ordinaire.0 as i64));
    let message = erreur_definition(
        &db,
        "CALL obrain.composition.definition($id) YIELD kind RETURN kind",
        params,
    );
    assert!(
        message.contains("RootNotKnowledge"),
        "une cible non-connaissance est NOMMÉE : {message}"
    );

    db.close().unwrap();
}

// ── 6. Lecture seule : elle répond, et elle n'écrit pas ──────────────────

#[test]
fn en_lecture_seule_les_trois_lectures_repondent_et_ne_modifient_rien() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");

    let (k, feuille) = {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        let comp = Composition::new(&db);
        let feuille = noeud(&db, "feuille", "f");
        let k = comp.construct(&spec(&[feuille], &[], &[])).unwrap();
        db.close().unwrap();
        (k, feuille)
    };

    let db = ObrainDB::open_read_only(&chemin).expect("ouverture en lecture seule");
    let avant = (db.node_count(), db.edge_count());

    // Les trois lectures passent MALGRÉ le mode lecture seule : sans leur
    // entrée dans `PROCEDURES_DE_LECTURE`, le planificateur les aurait classées
    // « écriture » et refusées avec `Transaction(ReadOnly)`.
    let definition = lire_definitions(&db, k);
    assert!(!definition.is_empty(), "definition répond en lecture seule");
    let projection = lire_resolution(&db, k);
    assert_eq!(
        projection,
        [feuille].into_iter().collect::<BTreeSet<_>>(),
        "resolve répond en lecture seule"
    );
    let r = db
        .execute(
            "CALL obrain.composition.list() YIELD node_id, canonical_key RETURN node_id, canonical_key",
        )
        .expect("list répond en lecture seule");
    assert!(
        r.rows
            .iter()
            .any(|l| l.first().and_then(Value::as_int64) == Some(k.0 as i64)),
        "list nomme K en lecture seule"
    );

    // Aucun effet : mêmes comptes de nœuds et d'arêtes.
    assert_eq!(
        (db.node_count(), db.edge_count()),
        avant,
        "les trois lectures n'ont rien ajouté ni retiré"
    );

    // Et l'écriture reste refusée sur cette base : la lecture n'a rien ouvert.
    let refus = db.execute("INSERT (:intrus {v: 1})");
    assert!(
        refus.is_err(),
        "une écriture sur une base en lecture seule doit être refusée"
    );

    db.close().unwrap();
}

// ── 7. La famille ne capte pas les noms voisins ──────────────────────────

#[test]
fn une_procedure_inconnue_de_la_famille_reste_inconnue() {
    let db = ObrainDB::new_in_memory();
    let e = db
        .execute("CALL obrain.composition.construire(1) YIELD kind RETURN kind")
        .expect_err("`construct` n'est PAS exposé en CALL");
    let message = e.to_string();
    assert!(
        message.contains("Unknown procedure"),
        "un nom non exposé doit rester inconnu, pas être interprété : {message}"
    );
    assert!(
        message.contains("obrain.composition.construire"),
        "le message nomme la procédure demandée : {message}"
    );
}

// ── 8. Découverte et sélection de colonnes ───────────────────────────────

#[test]
fn yield_partiel_et_order_by_s_appliquent_au_resultat_de_la_procedure() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    let f = noeud(&db, "feuille", "f");
    let sous = comp.construct(&spec(&[f], &[], &[])).expect("construction");
    let k = comp
        .construct(&spec(&[f], &[(sous, Some("b"), 1)], &[]))
        .expect("construction");

    // YIELD partiel : une seule colonne projetée, celle demandée.
    let r = db
        .execute(&format!(
            "CALL obrain.composition.definition({}) YIELD kind RETURN kind",
            k.0
        ))
        .expect("YIELD partiel");
    assert_eq!(r.columns, vec!["kind".to_string()]);
    let kinds: Vec<&str> = r
        .rows
        .iter()
        .filter_map(|l| l.first())
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(kinds.len(), 2, "un membre + un enfant : {kinds:?}");
    assert!(kinds.contains(&"member") && kinds.contains(&"child"));

    // ORDER BY sur une colonne de la procédure.
    let r = db
        .execute(&format!(
            "CALL obrain.composition.definition({}) YIELD kind, multiplicity \
             RETURN kind ORDER BY kind",
            k.0
        ))
        .expect("ORDER BY sur la sortie de procédure");
    let kinds: Vec<&str> = r
        .rows
        .iter()
        .filter_map(|l| l.first())
        .filter_map(Value::as_str)
        .collect();
    assert_eq!(kinds, vec!["child", "member"], "tri alphabétique appliqué");

    db.close().unwrap();
}

// ── 9. Arité exacte des identifiants et des bornes de `list` ──────────────

#[test]
fn arite_exacte_de_list_et_bornes_negatives_refusees() {
    let db = ObrainDB::new_in_memory();

    let trop = db.execute("CALL obrain.composition.list(1, 0, 1) YIELD node_id RETURN node_id");
    let message = trop
        .expect_err("trois arguments à list() doivent être REFUSÉS")
        .to_string();
    assert!(
        message.contains("at most 2 arguments"),
        "l'arité de list est bornée et dite : {message}"
    );

    let negatif = db.execute("CALL obrain.composition.list(-1) YIELD node_id RETURN node_id");
    let message = negatif
        .expect_err("une borne négative doit être REFUSÉE")
        .to_string();
    assert!(
        message.contains("non-negative integer"),
        "la borne négative est nommée : {message}"
    );
}

#[test]
fn arite_exacte_un_argument_de_trop_est_une_erreur() {
    let db = ObrainDB::new_in_memory();
    let trop = db.execute("CALL obrain.composition.definition(1, 2) YIELD kind RETURN kind");
    let message = trop
        .expect_err("un argument de trop doit être REFUSÉ")
        .to_string();
    assert!(
        message.contains("exactly 1 argument"),
        "l'arité est vérifiée, pas ignorée : {message}"
    );

    let absent =
        db.execute("CALL obrain.composition.resolve() YIELD participant RETURN participant");
    let message = absent
        .expect_err("l'argument manquant doit être REFUSÉ")
        .to_string();
    assert!(
        message.contains("requires 1 argument"),
        "l'argument manquant est nommé : {message}"
    );

    let mauvais_type = db.execute("CALL obrain.composition.definition('x') YIELD kind RETURN kind");
    let message = mauvais_type
        .expect_err("un type non entier doit être REFUSÉ")
        .to_string();
    assert!(
        message.contains("non-negative integer"),
        "le type attendu est nommé : {message}"
    );
}

// ── 10. Définition vide : identité lisible par `key` ─────────────────────

#[test]
fn definition_vide_reste_identifiable_par_key() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);

    // Une connaissance sans membre, sans sous-connaissance, sans relation.
    let vide = comp.construct(&spec_vide()).expect("construction vide");
    assert!(
        lire_definitions(&db, vide).is_empty(),
        "une définition vide ne rend aucune ligne à `definition` — c'est le cas limite"
    );

    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(vide.0 as i64));
    let r = db
        .execute_with_params(
            "CALL obrain.composition.key($id) YIELD node_id, canonical_key, construction_state \
             RETURN node_id, canonical_key, construction_state",
            params,
        )
        .expect("obrain.composition.key($id) doit être connue et répondre");
    assert_eq!(r.rows.len(), 1, "une seule ligne d'identité");
    let ligne = &r.rows[0];
    assert_eq!(ligne.first().and_then(Value::as_int64), Some(vide.0 as i64));
    assert_eq!(
        ligne.get(1).and_then(Value::as_str),
        comp.structural_key_of(vide).as_deref(),
        "l'identité locale est lisible même sans contenu"
    );
    assert_eq!(ligne.get(2).and_then(Value::as_str), Some("complete"));

    db.close().unwrap();
}

// ── 11. `list` est borné, et la borne porte sur la collecte ──────────────

#[test]
fn list_est_borne_par_defaut_et_se_pagine() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    let mut construites = Vec::new();
    for i in 0..5u32 {
        let f = noeud(&db, "feuille", &format!("f{i}"));
        construites.push(comp.construct(&spec(&[f], &[], &[])).unwrap());
    }
    construites.sort_unstable();
    assert_eq!(construites.len(), 5);

    // `list(2)` : deux lignes, pas cinq.
    let r = db
        .execute("CALL obrain.composition.list(2) YIELD node_id RETURN node_id")
        .expect("list(2)");
    assert_eq!(r.rows.len(), 2, "la BORNE s'applique à la collecte");

    // Pagination : `list(2, 2)` rend les deux suivantes, disjointes des premières.
    let r_premier = db
        .execute("CALL obrain.composition.list(2, 0) YIELD node_id RETURN node_id")
        .expect("list(2, 0)");
    let r_second = db
        .execute("CALL obrain.composition.list(2, 2) YIELD node_id RETURN node_id")
        .expect("list(2, 2)");
    let ids = |res: &obrain_engine::database::QueryResult| -> Vec<i64> {
        res.rows
            .iter()
            .filter_map(|l| l.first().and_then(Value::as_int64))
            .collect()
    };
    let page1 = ids(&r_premier);
    let page2 = ids(&r_second);
    assert_eq!(page1.len(), 2);
    assert_eq!(page2.len(), 2);
    assert!(
        page1.iter().all(|n| !page2.contains(n)),
        "les pages ne se recouvrent pas : {page1:?} / {page2:?}"
    );
    assert_eq!(
        page1,
        construites[0..2]
            .iter()
            .map(|n| n.0 as i64)
            .collect::<Vec<_>>(),
        "l'ordre est stable (identifiants croissants) donc la pagination est sûre"
    );

    // Union des pages sur TOUTE la surface : 2 par 2 jusqu'à épuisement.
    let mut union: Vec<i64> = Vec::new();
    let mut page = 0usize;
    loop {
        let r = db
            .execute(&format!(
                "CALL obrain.composition.list(2, {}) YIELD node_id RETURN node_id",
                page * 2
            ))
            .expect("list paginé");
        if r.rows.is_empty() {
            break;
        }
        union.extend(ids(&r));
        page += 1;
        assert!(
            page <= 10,
            "la pagination doit s'arrêter sur 5 connaissances"
        );
    }
    assert_eq!(
        union,
        construites.iter().map(|n| n.0 as i64).collect::<Vec<_>>(),
        "l'union des pages donne EXACTEMENT l'inventaire, dans l'ordre croissant, \
         sans recouvrement ni trou (préfixe croissant du backend + tri de page)"
    );

    // `list(0)` : aucune ligne, sans erreur.
    let r = db
        .execute("CALL obrain.composition.list(0) YIELD node_id RETURN node_id")
        .expect("list(0)");
    assert!(r.rows.is_empty(), "une borne nulle rend zéro ligne");

    db.close().unwrap();
}

// ── 12. Portée : l'inventaire suit le graphe ACTIF de la session ─────────

#[test]
fn l_inventaire_ne_sort_pas_du_graphe_actif_de_la_session() {
    let td = tempfile::tempdir().unwrap();
    let db = ObrainDB::open_substrate(td.path().join("kb")).unwrap();
    let comp = Composition::new(&db);
    let f = noeud(&db, "feuille", "dans le graphe par defaut");
    let k = comp.construct(&spec(&[f], &[], &[])).unwrap();

    // MESURÉ : `ObrainDB::execute` n'a pas de session durable — `USE GRAPH`
    // ne survit pas d'un appel au suivant. La portée se prouve donc sur une
    // SESSION explicite, celle qui porte le graphe actif.
    let session = db.session();

    // Présente dans le graphe par défaut.
    let r = session
        .execute("CALL obrain.composition.list() YIELD node_id RETURN node_id")
        .expect("list() sur le graphe par défaut");
    assert!(
        r.rows
            .iter()
            .any(|l| l.first().and_then(Value::as_int64) == Some(k.0 as i64)),
        "K est inventoriée dans son propre graphe"
    );

    // La session se déplace sur un AUTRE graphe : l'inventaire ne doit plus la voir.
    session
        .execute("CREATE GRAPH autre")
        .expect("création du graphe nommé");
    session
        .execute("USE GRAPH autre")
        .expect("bascule de graphe actif");
    let r = session
        .execute("CALL obrain.composition.list() YIELD node_id RETURN node_id")
        .expect("list() sur le graphe nommé");
    assert!(
        r.rows
            .iter()
            .all(|l| l.first().and_then(Value::as_int64) != Some(k.0 as i64)),
        "l'inventaire lit le STORE DE LA SESSION, pas un store global : {:?}",
        r.rows
    );
    // Et la lecture directe d'un identifiant d'un autre graphe ne le trouve pas.
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(k.0 as i64));
    let message = match session.execute_with_params(
        "CALL obrain.composition.key($id) YIELD node_id RETURN node_id",
        params,
    ) {
        Ok(r) => panic!(
            "hors du graphe actif, K ne doit pas être lisible : {:?}",
            r.rows
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        message.contains("RootMissing"),
        "hors du graphe actif, la connaissance est ABSENTE (pas d'escalade) : {message}"
    );

    db.close().unwrap();
}

// ── 13. Découverte : `obrain.procedures()` publie les quatre formes ─────

#[test]
fn obrain_procedures_publie_les_quatre_formes_avec_leurs_colonnes() {
    let db = ObrainDB::new_in_memory();
    let r = db
        .execute(
            "CALL obrain.procedures() YIELD name, parameters, output_columns \
             RETURN name, parameters, output_columns",
        )
        .expect("obrain.procedures() est la découverte annoncée par le message d'erreur");
    let index: HashMap<String, usize> = r
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| (c.clone(), i))
        .collect();
    let ligne = |nom: &str| -> Option<(&str, &str)> {
        r.rows.iter().find_map(|l| {
            let champ = |col: &str| {
                l.get(*index.get(col).expect("colonne de obrain.procedures"))
                    .and_then(Value::as_str)
            };
            (champ("name") == Some(nom)).then(|| {
                (
                    champ("parameters").unwrap_or(""),
                    champ("output_columns").unwrap_or(""),
                )
            })
        })
    };

    // Les quatre noms sont publiés, avec leurs paramètres et leurs colonnes
    // EXACTS — c'est la surface qu'un consommateur (This, Atelier) peut coder.
    let definition = ligne("obrain.composition.definition").expect("definition publiée");
    assert_eq!(definition.0, "node_id (Int64)");
    assert_eq!(
        definition.1,
        "kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state"
    );

    let resolve = ligne("obrain.composition.resolve").expect("resolve publiée");
    assert_eq!(resolve.0, "node_id (Int64)");
    assert_eq!(resolve.1, "participant");

    let key = ligne("obrain.composition.key").expect("key publiée");
    assert_eq!(key.0, "node_id (Int64)");
    assert_eq!(key.1, "node_id, canonical_key, construction_state");

    let list = ligne("obrain.composition.list").expect("list publiée");
    assert_eq!(
        list.0,
        "limit (Int64, default 1000), offset (Int64, default 0)"
    );
    assert_eq!(list.1, "node_id, canonical_key, construction_state");

    // Et le registre des algorithmes est toujours là.
    assert!(
        ligne("obrain.pagerank").is_some(),
        "les algorithmes du registre restent publiés"
    );
}
