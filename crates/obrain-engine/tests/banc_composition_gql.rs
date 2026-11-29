//! Banc des formes GQL de composition — scénario § 13.2 de
//! `docs/GQL_FORMES_REFERENCE.md`.
//!
//! Base de référence : **`6d70cee8`** (`main`, la primitive compositionnelle est
//! portée par le squash de #455 `6c517184`). Ce banc rejoue la parité et les
//! mesures sur la **procédure actuelle**, pas sur la base d'exposition `cf6864c3`
//! (parent de la branche historique `bench/composition-gql`). Il vit sur la
//! branche de suivi `suivi/gql-mesures-composition-recherche`, distincte de la PR
//! de référence #451 (fusionnée) : il n'y est pas inclus.
//!
//! Ordre des vérifications, sans chronomètre :
//!   1. la fixture est valide — une fixture invalide **échoue**, elle ne saute pas ;
//!   2. GQL = Rust pour les quatre formes, sur la **même** base ;
//!   3. diamant et rôles : `resolve` compte chaque feuille une fois, `definition`
//!      garde les deux rôles distincts ;
//!   4. réouverture : les quatre formes rendent la même chose après `close()` ;
//!   5. plat vs factorisé : le résultat est **explicitement** équivalent ;
//!   6. bornes, pagination et erreurs nommées.
//!
//! Chronométrage : **aucun** par défaut. `OBRAIN_MESURE_COMPOSITION=<dir>` l'active
//! (`mesure_composition`) et écrit deux TSV : séries (p50/p95/p99) et échantillons.
//!
//! ```bash
//! cargo test -p obrain-engine --features algos --test banc_composition_gql
//! OBRAIN_MESURE_COMPOSITION=/tmp/banc-comp cargo test --release -p obrain-engine \
//!   --features algos --test banc_composition_gql mesure -- --nocapture --test-threads=1
//! ```
#![cfg(feature = "algos")]

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Instant;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use obrain_engine::composition::{ChildRef, Composition, KnowledgeSpec, Relation};
use tempfile::TempDir;

/// Graine des fixtures (aucun tirage ici, mais consignée pour la reproduction).
const GRAINE: u64 = 2026_1129;

// ── Fixture du scénario § 13.2 ───────────────────────────────────────────

/// Le modèle : un **diamant** (`ka` référencé sous deux rôles) et une
/// sous-connaissance simple (`kb`), construits par la voie Rust — la même base sert
/// ensuite aux appels GQL.
struct Modele {
    _td: TempDir,
    db: ObrainDB,
    a1: NodeId,
    a2: NodeId,
    racine: NodeId,
    ka: NodeId,
    kb: NodeId,
    k: NodeId,
}

fn spec(members: &[NodeId], children: &[(NodeId, Option<&str>, usize)]) -> KnowledgeSpec {
    KnowledgeSpec {
        members: members.iter().copied().collect(),
        children: children
            .iter()
            .map(|&(target, role, n)| {
                (
                    ChildRef {
                        target,
                        role: role.map(str::to_string),
                    },
                    n,
                )
            })
            .collect(),
        relations: BTreeMap::new(),
    }
}

fn noeud(db: &ObrainDB, label: &str, nom: &str) -> NodeId {
    db.create_node_with_props(&[label], [("nom", Value::from(nom))])
}

fn modele() -> Modele {
    let td = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate(td.path().join("kb")).expect("open_substrate");
    let comp = Composition::new(&db);

    let a1 = noeud(&db, "feuille", "a1");
    let a2 = noeud(&db, "feuille", "a2");
    let racine = noeud(&db, "feuille", "racine");

    let ka = comp
        .construct(&spec(&[a1], &[]))
        .expect("construct ka (Rust)");
    let kb = comp
        .construct(&spec(&[a2], &[]))
        .expect("construct kb (Rust)");
    // Le diamant : `ka` atteint par DEUX rôles distincts, `kb` une fois. Une même
    // référence sous deux chemins n'est pas un cycle.
    let k = comp
        .construct(&spec(
            &[racine],
            &[
                (ka, Some("gauche"), 1),
                (ka, Some("droite"), 1),
                (kb, None, 1),
            ],
        ))
        .expect("construct k (Rust)");

    Modele {
        _td: td,
        db,
        a1,
        a2,
        racine,
        ka,
        kb,
        k,
    }
}

// ── Lecture des résultats GQL ────────────────────────────────────────────

type LigneDefinition = (
    String,
    Option<i64>,
    Option<String>,
    i64,
    Option<String>,
    Option<i64>,
    Option<i64>,
);

fn entier(v: &Value) -> i64 {
    v.as_int64().expect("entier attendu")
}

fn texte(v: &Value) -> String {
    v.as_str().expect("chaîne attendue").to_string()
}

fn opt_entier(v: &Value) -> Option<i64> {
    v.as_int64()
}

fn opt_texte(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn appeler(db: &ObrainDB, requete: &str, id: NodeId) -> obrain_engine::database::QueryResult {
    let mut params = HashMap::new();
    params.insert("id".to_string(), Value::Int64(id.0 as i64));
    db.execute_with_params(requete, params)
        .unwrap_or_else(|e| panic!("CALL sur {id:?} : {e}"))
}

fn definition_gql(
    db: &ObrainDB,
    id: NodeId,
) -> (
    BTreeSet<LigneDefinition>,
    Vec<(Option<String>, Option<String>)>,
) {
    let r = appeler(
        db,
        "CALL obrain.composition.definition($id) YIELD kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state \
         RETURN kind, target, role, multiplicity, rel_type, src, dst, canonical_key, construction_state",
        id,
    );
    assert_eq!(
        r.columns,
        [
            "kind",
            "target",
            "role",
            "multiplicity",
            "rel_type",
            "src",
            "dst",
            "canonical_key",
            "construction_state"
        ],
        "colonnes de obrain.composition.definition"
    );
    let lignes = r
        .rows
        .iter()
        .map(|l| {
            (
                texte(&l[0]),
                opt_entier(&l[1]),
                opt_texte(&l[2]),
                entier(&l[3]),
                opt_texte(&l[4]),
                opt_entier(&l[5]),
                opt_entier(&l[6]),
            )
        })
        .collect();
    let identite = r
        .rows
        .iter()
        .map(|l| (opt_texte(&l[7]), opt_texte(&l[8])))
        .collect();
    (lignes, identite)
}

fn definition_rust(comp: &Composition<'_, ObrainDB>, id: NodeId) -> BTreeSet<LigneDefinition> {
    let s = comp.read_spec(id).expect("read_spec (Rust)");
    let mut out = BTreeSet::new();
    for m in &s.members {
        out.insert((
            "member".to_string(),
            Some(m.0 as i64),
            None,
            1,
            None,
            None,
            None,
        ));
    }
    for (enfant, n) in &s.children {
        out.insert((
            "child".to_string(),
            Some(enfant.target.0 as i64),
            enfant.role.clone(),
            *n as i64,
            None,
            None,
            None,
        ));
    }
    for (r, n) in &s.relations {
        out.insert((
            "relation".to_string(),
            None,
            r.role.clone(),
            *n as i64,
            Some(r.rel_type.clone()),
            Some(r.src.0 as i64),
            Some(r.dst.0 as i64),
        ));
    }
    out
}

fn resolve_gql(db: &ObrainDB, id: NodeId) -> BTreeSet<NodeId> {
    let r = appeler(
        db,
        "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
        id,
    );
    assert_eq!(r.columns, ["participant"], "colonnes de resolve");
    r.rows
        .iter()
        .map(|l| NodeId(entier(&l[0]) as u64))
        .collect()
}

fn key_gql(db: &ObrainDB, id: NodeId) -> (i64, Option<String>, Option<String>) {
    let r = appeler(
        db,
        "CALL obrain.composition.key($id) YIELD node_id, canonical_key, construction_state \
         RETURN node_id, canonical_key, construction_state",
        id,
    );
    assert_eq!(
        r.columns,
        ["node_id", "canonical_key", "construction_state"],
        "colonnes de key"
    );
    assert_eq!(r.rows.len(), 1, "key rend UNE ligne");
    let l = &r.rows[0];
    (entier(&l[0]), opt_texte(&l[1]), opt_texte(&l[2]))
}

fn list_gql(db: &ObrainDB, args: &str) -> Vec<i64> {
    let requete = format!("CALL obrain.composition.list({args}) YIELD node_id RETURN node_id");
    let r = db
        .execute(&requete)
        .unwrap_or_else(|e| panic!("list({args}) : {e}"));
    assert_eq!(r.columns, ["node_id"], "colonnes de list");
    r.rows.iter().map(|l| entier(&l[0])).collect()
}

/// Les porteurs du label de connaissance, lus SANS la procédure : oracle de `list`.
fn porteurs_label(db: &ObrainDB) -> Vec<i64> {
    let r = db
        .execute("MATCH (n:structure) RETURN id(n) AS id")
        .expect("MATCH (n:structure)");
    let mut ids: Vec<i64> = r.rows.iter().map(|l| entier(&l[0])).collect();
    ids.sort_unstable();
    ids
}

// ── 1. Fixture ───────────────────────────────────────────────────────────

#[test]
fn fixture_est_valide() {
    let m = modele();
    let comp = Composition::new(&m.db);
    let n =
        m.db.execute("MATCH (n:feuille) RETURN count(n) AS c")
            .expect("count feuille");
    assert_eq!(entier(&n.rows[0][0]), 3, "trois feuilles : a1, a2, racine");
    let k =
        m.db.execute("MATCH (n:structure) RETURN count(n) AS c")
            .expect("count structure");
    assert_eq!(entier(&k.rows[0][0]), 3, "trois connaissances : ka, kb, k");
    assert_eq!(
        comp.resolve(m.k).expect("resolve k"),
        [m.racine, m.a1, m.a2].into_iter().collect::<BTreeSet<_>>(),
        "oracle Rust de la fixture (diamant aplati, a1 une fois)"
    );
    assert_eq!(GRAINE, 2026_1129, "graine consignée");
}

// ── 2. definition : GQL = Rust, diamant et rôles ─────────────────────────

#[test]
fn definition_parite_et_diamant() {
    let m = modele();
    let comp = Composition::new(&m.db);

    let (gql, identite_gql) = definition_gql(&m.db, m.k);
    let rust = definition_rust(&comp, m.k);
    assert_eq!(gql, rust, "definition : GQL ≠ read_spec (Rust)");

    assert_eq!(gql.len(), 4, "1 membre + 3 références d'enfants : {gql:?}");
    let enfants: Vec<&LigneDefinition> = gql.iter().filter(|l| l.0 == "child").collect();
    assert_eq!(enfants.len(), 3, "trois références d'enfants");
    let roles: BTreeSet<Option<&str>> = enfants.iter().map(|e| e.2.as_deref()).collect();
    assert!(
        roles.contains(&Some("gauche")) && roles.contains(&Some("droite")),
        "les deux rôles de `ka` restent distincts : {roles:?}"
    );
    assert!(
        enfants
            .iter()
            .all(|e| e.1 == Some(m.ka.0 as i64) || e.1 == Some(m.kb.0 as i64)),
        "la définition DIRECTE ne descend pas dans les sous-connaissances"
    );
    assert!(
        enfants.iter().all(|e| e.3 == 1),
        "chaque (cible, rôle) est une occurrence unique"
    );

    // Identité : la même clé et le même état sur TOUTES les lignes, égaux à la Rust.
    let cle = comp.structural_key_of(m.k).expect("clé de k");
    let etat = comp.construction_state_of(m.k).expect("état de k");
    assert!(
        identite_gql
            .iter()
            .all(|(c, e)| c.as_deref() == Some(cle.as_str()) && e.as_deref() == Some(etat.as_str())),
        "canonical_key/construction_state identiques sur chaque ligne : {identite_gql:?}"
    );
}

// ── 3. resolve : projection transitive, chaque feuille UNE fois ──────────

#[test]
fn resolve_parite_et_projection() {
    let m = modele();
    let comp = Composition::new(&m.db);

    let gql = resolve_gql(&m.db, m.k);
    let rust = comp.resolve(m.k).expect("resolve (Rust)");
    assert_eq!(gql, rust, "resolve : GQL ≠ Rust");

    // Profondeur et nombre de participants, DOCUMENTÉS et vérifiés. Le diamant
    // `k` est à profondeur 2 : `k` (niveau 0) référence `ka`/`kb` (niveau 1),
    // qui portent `a1`/`a2` (niveau 2). `ka` est référencé DEUX fois (rôles
    // `gauche`/`droite`), pourtant sa feuille `a1` n'apparaît QU'UNE fois :
    // la projection est ensembliste, pas un multi-chemin. Nombre de
    // participants : 3 (`racine`, `a1`, `a2`) — les sous-connaissances
    // intermédiaires `ka`/`kb` ne sont pas elles-mêmes des participants.
    assert_eq!(
        gql,
        [m.racine, m.a1, m.a2].into_iter().collect::<BTreeSet<_>>(),
        "le diamant ne duplique pas a1 ; 3 participants à profondeur 2"
    );

    // Les sous-connaissances elles-mêmes ne sont pas des participants.
    assert!(
        !gql.contains(&m.ka) && !gql.contains(&m.kb),
        "resolve rend les feuilles, pas les sous-connaissances"
    );
    // Une connaissance vide projette au moins son racine.
    let vide = Composition::new(&m.db)
        .construct(&spec(&[m.a2], &[]))
        .expect("construct vide");
    assert_eq!(
        resolve_gql(&m.db, vide),
        [m.a2].into_iter().collect::<BTreeSet<_>>(),
        "une connaissance d'un seul membre projette ce membre"
    );
}

// ── 4. key : identité locale, y compris quand la définition est vide ─────

#[test]
fn key_parite_et_definition_vide() {
    let m = modele();
    let comp = Composition::new(&m.db);

    let (id, cle, etat) = key_gql(&m.db, m.k);
    assert_eq!(id, m.k.0 as i64, "key rend l'id demandé");
    assert_eq!(cle, comp.structural_key_of(m.k), "clé structurelle");
    assert_eq!(
        etat,
        comp.construction_state_of(m.k),
        "état de construction"
    );

    // Définition vide : `definition` n'a aucune ligne, `key` reste lisible.
    let vide = comp
        .construct(&KnowledgeSpec {
            members: BTreeSet::new(),
            children: BTreeMap::new(),
            relations: BTreeMap::new(),
        })
        .expect("construct d'une connaissance vide");
    let (lignes, _) = definition_gql(&m.db, vide);
    assert!(lignes.is_empty(), "définition vide : aucune ligne");
    let (id, cle, etat) = key_gql(&m.db, vide);
    assert_eq!(id, vide.0 as i64);
    assert_eq!(cle, comp.structural_key_of(vide));
    assert_eq!(etat, comp.construction_state_of(vide));
}

// ── 5. list : inventaire, borne et pagination ────────────────────────────

#[test]
fn list_parite_borne_et_pagination() {
    let m = modele();
    let attendu = porteurs_label(&m.db);
    assert_eq!(attendu.len(), 3, "trois connaissances portent le label");

    assert_eq!(
        list_gql(&m.db, ""),
        attendu,
        "list() = porteurs du label, triés"
    );
    assert_eq!(
        list_gql(&m.db, "2"),
        attendu[..2],
        "list(2) : deux premières"
    );
    assert_eq!(
        list_gql(&m.db, "2, 2"),
        attendu[2..],
        "list(2, 2) : les suivantes"
    );
    assert!(list_gql(&m.db, "0").is_empty(), "list(0) : aucune ligne");
    assert!(
        list_gql(&m.db, "10, 100").is_empty(),
        "offset au-delà de l'inventaire : vide, pas d'erreur"
    );
}

// ── 6. Réouverture : les quatre formes rendent la même chose ─────────────

#[test]
fn reouverture_parite() {
    let td = tempfile::tempdir().expect("tempdir");
    let chemin = td.path().join("kb");
    let avant = {
        let db = ObrainDB::open_substrate(&chemin).expect("open");
        let comp = Composition::new(&db);
        let a1 = noeud(&db, "feuille", "a1");
        let a2 = noeud(&db, "feuille", "a2");
        let racine = noeud(&db, "feuille", "racine");
        let ka = comp.construct(&spec(&[a1], &[])).expect("ka");
        let kb = comp.construct(&spec(&[a2], &[])).expect("kb");
        let k = comp
            .construct(&spec(
                &[racine],
                &[
                    (ka, Some("gauche"), 1),
                    (ka, Some("droite"), 1),
                    (kb, None, 1),
                ],
            ))
            .expect("k");
        let avant = (
            definition_gql(&db, k).0,
            resolve_gql(&db, k),
            key_gql(&db, k),
            list_gql(&db, ""),
        );
        db.close().expect("close");
        avant
    };

    let db = ObrainDB::open_substrate(&chemin).expect("réouverture");
    let comp = Composition::new(&db);
    let (id_avant, _, _) = avant.2;
    let k = NodeId(u64::try_from(id_avant).expect("id positif"));
    let apres = (
        definition_gql(&db, k).0,
        resolve_gql(&db, k),
        key_gql(&db, k),
        list_gql(&db, ""),
    );
    assert_eq!(apres.0, avant.0, "definition après réouverture");
    assert_eq!(apres.1, avant.1, "resolve après réouverture");
    assert_eq!(apres.2, avant.2, "key après réouverture");
    assert_eq!(apres.3, avant.3, "list après réouverture");
    assert_eq!(
        apres.1,
        comp.resolve(k).expect("resolve Rust après réouverture"),
        "l'oracle Rust tient aussi après réouverture"
    );
    db.close().expect("close final");
}

// ── 7. Plat vs factorisé : résultat EXPLICITEMENT équivalent ─────────────

/// Projection **à plat** : parcours d'un saut depuis la racine, PLUS la racine
/// elle-même, dans un ensemble dédupliqué.
///
/// C'est la MÊME fonction qui sert de **preuve** (comparaison de contenu) et de
/// **mesure** : la fermeture chronométrée fait donc exactement le travail comparé,
/// ni plus (pas de MATCH nu), ni moins (pas d'ensemble sans la racine). Une
/// correction antérieure mesurait le seul `MATCH` — deux participants matériels
/// contre trois dans l'ensemble — et comparait donc deux choses différentes.
fn projection_plate(db: &ObrainDB, racine: NodeId) -> BTreeSet<NodeId> {
    let res = db
        .execute(&format!(
            "MATCH (r)-[:uses]->(x) WHERE id(r) = {} RETURN id(x) AS id",
            racine.0
        ))
        .expect("parcours plat");
    let mut out: BTreeSet<NodeId> = res
        .rows
        .iter()
        .map(|l| NodeId(entier(&l[0]) as u64))
        .collect();
    out.insert(racine);
    out
}

/// Le même contenu encodé **à plat** : des nœuds et des arêtes, aucune référence de
/// composition. L'équivalence est affirmée, pas supposée : on compare les ensembles.
#[test]
fn plat_et_factorise_donnent_le_meme_resultat() {
    let m = modele();
    let factorise = resolve_gql(&m.db, m.k);

    let td = tempfile::tempdir().expect("tempdir plat");
    let plat = ObrainDB::open_substrate(td.path().join("plat")).expect("open plat");
    let r = noeud(&plat, "feuille", "racine");
    let a1 = noeud(&plat, "feuille", "a1");
    let a2 = noeud(&plat, "feuille", "a2");
    plat.create_edge(r, a1, "uses");
    plat.create_edge(r, a2, "uses");

    let plat_participants = projection_plate(&plat, r);

    // Égalité de CONTENU : même nombre de participants et mêmes rôles sémantiques.
    assert_eq!(
        plat_participants.len(),
        factorise.len(),
        "plat et factorisé projettent le même nombre de participants"
    );
    let noms_factorise: BTreeSet<String> =
        factorise.iter().map(|n| nom_du_noeud(&m.db, *n)).collect();
    let noms_plat: BTreeSet<String> = plat_participants
        .iter()
        .map(|n| nom_du_noeud(&plat, *n))
        .collect();
    assert_eq!(
        noms_factorise, noms_plat,
        "les participants sont les mêmes nœuds, désignés par leur nom"
    );
    assert_eq!(
        noms_factorise,
        ["a1", "a2", "racine"]
            .iter()
            .map(|s| (*s).to_string())
            .collect::<BTreeSet<_>>(),
        "contenu attendu des deux encodages"
    );
}

/// Le nom d'un nœud, lu par GQL (les deux encodages partagent la propriété `nom`).
fn nom_du_noeud(db: &ObrainDB, id: NodeId) -> String {
    let r = db
        .execute(&format!(
            "MATCH (n) WHERE id(n) = {} RETURN n.nom AS nom",
            id.0
        ))
        .expect("nom du nœud");
    texte(&r.rows[0][0])
}

// ── 8. Bornes et erreurs nommées ─────────────────────────────────────────

#[test]
fn erreurs_nommees_et_arite() {
    let td = tempfile::tempdir().expect("tempdir");
    let db = ObrainDB::open_substrate(td.path().join("kb")).expect("open");

    // Cycle : construit à la main (construct ne crée pas de cycle de lui-même).
    let k1 = db.create_node(&["structure"]);
    let k2 = db.create_node(&["structure"]);
    db.create_edge(k1, k2, "child");
    db.create_edge(k2, k1, "child");
    let e = db
        .execute_with_params(
            "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
            HashMap::from([("id".to_string(), Value::Int64(k1.0 as i64))]),
        )
        .expect_err("un cycle doit échouer");
    let msg = e.to_string();
    assert!(
        msg.contains("Cycle"),
        "cycle nommé, pas « erreur interne » : {msg}"
    );
    assert!(
        msg.contains("obrain.composition.resolve"),
        "le message nomme la procédure : {msg}"
    );

    // Référence absente.
    let k3 = db.create_node(&["structure"]);
    db.create_edge(k3, NodeId(9_000_001), "child");
    let e = db
        .execute_with_params(
            "CALL obrain.composition.resolve($id) YIELD participant RETURN participant",
            HashMap::from([("id".to_string(), Value::Int64(k3.0 as i64))]),
        )
        .expect_err("référence absente");
    assert!(
        e.to_string().contains("MissingReference"),
        "référence absente nommée : {e}"
    );

    // Racine inconnue.
    let e = db
        .execute_with_params(
            "CALL obrain.composition.key($id) YIELD node_id RETURN node_id",
            HashMap::from([("id".to_string(), Value::Int64(9_000_002))]),
        )
        .expect_err("racine inconnue");
    assert!(
        e.to_string().contains("RootMissing"),
        "racine inconnue nommée : {e}"
    );

    // Arité exacte.
    let e = db
        .execute("CALL obrain.composition.definition(1, 2) YIELD kind RETURN kind")
        .expect_err("deux arguments refusés");
    assert!(e.to_string().contains("exactly 1 argument"), "arité : {e}");

    // Une forme d'écriture n'existe pas.
    let e = db
        .execute("CALL obrain.composition.construire(1) YIELD kind RETURN kind")
        .expect_err("écriture non exposée");
    assert!(
        e.to_string().contains("Unknown procedure"),
        "aucune écriture de composition n'est exposée : {e}"
    );
}

// ── 9. Mesure p50/p95 (hors CI, activée par variable d'environnement) ────

fn echantillons<F: FnMut()>(n: usize, mut f: F) -> Vec<u128> {
    let mut out = Vec::with_capacity(n);
    for _ in 0..n {
        let t = Instant::now();
        f();
        out.push(t.elapsed().as_nanos());
    }
    out
}

fn centile(trie: &[u128], p: f64) -> u128 {
    let i = ((trie.len() as f64 * p).ceil() as usize).max(1) - 1;
    trie[i.min(trie.len() - 1)]
}

#[test]
fn mesure_composition() {
    let Ok(dir) = std::env::var("OBRAIN_MESURE_COMPOSITION") else {
        eprintln!("CHRONO NON AUTORISE : mesure_composition (OBRAIN_MESURE_COMPOSITION absent)");
        return;
    };
    let n_chaud = 200_usize;
    let n_froid = 20_usize;
    let sha = std::env::var("OBRAIN_MESURE_SHA").unwrap_or_else(|_| "inconnu".to_string());
    let hote = std::env::var("OBRAIN_MESURE_HOTE").unwrap_or_else(|_| "non declare".to_string());

    let m = modele();
    let comp = Composition::new(&m.db);
    let mut series: Vec<(String, String, u64, Vec<u128>)> = Vec::new();

    // Formes répétées sur la même base (chaud).
    for (nom, mut f) in [
        (
            "gql:composition.definition",
            Box::new(|| {
                definition_gql(&m.db, m.k);
            }) as Box<dyn FnMut()>,
        ),
        (
            "rust:read_spec",
            Box::new(|| {
                comp.read_spec(m.k).expect("read_spec");
            }) as Box<dyn FnMut()>,
        ),
        (
            "gql:composition.resolve",
            Box::new(|| {
                resolve_gql(&m.db, m.k);
            }) as Box<dyn FnMut()>,
        ),
        (
            "rust:resolve",
            Box::new(|| {
                comp.resolve(m.k).expect("resolve");
            }) as Box<dyn FnMut()>,
        ),
        (
            "gql:composition.key",
            Box::new(|| {
                key_gql(&m.db, m.k);
            }) as Box<dyn FnMut()>,
        ),
        (
            "gql:composition.list",
            Box::new(|| {
                list_gql(&m.db, "1000");
            }) as Box<dyn FnMut()>,
        ),
    ] {
        series.push((
            nom.to_string(),
            "repete".to_string(),
            n_chaud as u64,
            echantillons(n_chaud, &mut f),
        ));
    }

    // Formes « premier appel » : une base neuve par échantillon.
    let mut froid = Vec::with_capacity(n_froid);
    for _ in 0..n_froid {
        let t = Instant::now();
        let x = modele();
        let _ = resolve_gql(&x.db, x.k);
        froid.push(t.elapsed().as_nanos());
    }
    series.push((
        "gql:composition.resolve(base neuve, modele+résolution)".to_string(),
        "premier_appel".to_string(),
        n_froid as u64,
        froid,
    ));

    // Plat vs factorisé : même grandeur, deux encodages.
    let td = tempfile::tempdir().expect("tempdir plat");
    let plat = ObrainDB::open_substrate(td.path().join("plat")).expect("open plat");
    let r = noeud(&plat, "feuille", "racine");
    let a1 = noeud(&plat, "feuille", "a1");
    let a2 = noeud(&plat, "feuille", "a2");
    plat.create_edge(r, a1, "uses");
    plat.create_edge(r, a2, "uses");
    // ÉQUIVALENCE VÉRIFIÉE AVANT DE MESURER : on ne chronomètre pas deux
    // projections différentes. Même helper des deux côtés, racine incluse et
    // ensemble dédupliqué.
    let factorise = resolve_gql(&m.db, m.k);
    let plat_participants = projection_plate(&plat, r);
    assert_eq!(
        plat_participants.len(),
        factorise.len(),
        "plat vs factorisé : même nombre de participants avant mesure"
    );
    assert_eq!(
        plat_participants
            .iter()
            .map(|n| nom_du_noeud(&plat, *n))
            .collect::<BTreeSet<_>>(),
        factorise
            .iter()
            .map(|n| nom_du_noeud(&m.db, *n))
            .collect::<BTreeSet<_>>(),
        "plat vs factorisé : mêmes participants avant toute mesure"
    );
    let mut f_plat = || {
        projection_plate(&plat, r);
    };
    series.push((
        "gql:plat(projection, même ensemble)".to_string(),
        "repete".to_string(),
        n_chaud as u64,
        echantillons(n_chaud, &mut f_plat),
    ));

    let chemin = std::path::Path::new(&dir);
    std::fs::create_dir_all(chemin).expect("creation du repertoire de mesure");
    let mut lignes = vec!["forme\tmode\tgraine\tn\tp50_us\tp95_us\tp99_us\tsha\thote".to_string()];
    let mut bruts = vec!["forme\tmode\techantillon_ns".to_string()];
    for (forme, mode, n, mut ech) in series {
        ech.sort_unstable();
        let p50 = centile(&ech, 0.50);
        let p95 = centile(&ech, 0.95);
        let p99 = centile(&ech, 0.99);
        lignes.push(format!(
            "{forme}\t{mode}\t{GRAINE}\t{n}\t{:.3}\t{:.3}\t{:.3}\t{sha}\t{hote}",
            p50 as f64 / 1000.0,
            p95 as f64 / 1000.0,
            p99 as f64 / 1000.0
        ));
        for (i, e) in ech.iter().enumerate() {
            bruts.push(format!("{forme}\t{mode}\t{i}\t{e}"));
        }
    }
    std::fs::write(chemin.join("composition_gql.tsv"), lignes.join("\n") + "\n")
        .expect("ecriture du TSV");
    std::fs::write(
        chemin.join("composition_gql_bruts.tsv"),
        bruts.join("\n") + "\n",
    )
    .expect("ecriture des bruts");
    eprintln!("MESURE ECRITE : {}", chemin.display());
}
