//! ── L'INDEX VECTORIEL SURVIT À LA RÉOUVERTURE (O-VEC C3) ────────────────────
//!
//! Une base fermée puis rouverte sans écriture retrouve son index vectoriel
//! depuis ses zones nommées (`substrate.tier{0,1,2}.<label>.<prop>`) : zéro
//! reconstruction, mêmes résultats. Toute incohérence (écriture depuis, zone
//! corrompue ou absente, écriture qui a contourné le moteur) fait
//! RECONSTRUIRE — jamais lire un index périmé.
//!
//! Vecteurs 64-d structurés (recette du dépôt), base substrat sur répertoire
//! temporaire ; le chemin « projection apprise » de bout en bout est l'objet de
//! C4 (le moteur refuse encore dim > 384 à `create_vector_index`).

#![cfg(feature = "vector-index")]

use std::path::Path;

use obrain_common::types::{NodeId, Value};
use obrain_engine::ObrainDB;
use obrain_substrate::file::zone::nom_d_index;

const D: usize = 64;
const N: usize = 500;
const NQ: usize = 40;
const K: usize = 10;
const CENTRES: usize = 25;

struct SplitMix(u64);

impl SplitMix {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }
    fn unit(&mut self) -> f32 {
        ((self.next_u64() >> 11) as f64 / (1u64 << 53) as f64) as f32
    }
    fn gauss(&mut self) -> f32 {
        let u1 = self.unit().max(1e-7);
        let u2 = self.unit();
        (-2.0 * f64::from(u1).ln()).sqrt() as f32 * (2.0 * std::f32::consts::PI * u2).cos()
    }
}

fn normaliser(v: &mut [f32]) {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    for x in v.iter_mut() {
        *x /= n;
    }
}

fn direction(rng: &mut SplitMix) -> Vec<f32> {
    let mut v: Vec<f32> = (0..D).map(|_| rng.gauss()).collect();
    normaliser(&mut v);
    v
}

fn structures(n: usize, graine: u64) -> Vec<Vec<f32>> {
    let mut rng = SplitMix(graine);
    let centres: Vec<Vec<f32>> = (0..CENTRES).map(|_| direction(&mut rng)).collect();
    (0..n)
        .map(|i| {
            let u = direction(&mut rng);
            let c = &centres[i % CENTRES];
            let mut v: Vec<f32> = (0..D).map(|k| c[k] + 0.25 * u[k]).collect();
            normaliser(&mut v);
            v
        })
        .collect()
}

fn ouvrir(dir: &Path) -> ObrainDB {
    ObrainDB::open_substrate(dir).expect("ouverture de la base substrat")
}

fn ecrire(db: &ObrainDB, corpus: &[Vec<f32>]) -> Vec<NodeId> {
    corpus
        .iter()
        .map(|v| {
            let id = db.create_node(&["Doc"]);
            db.set_node_property(id, "emb", Value::Vector(v.clone().into()));
            id
        })
        .collect()
}

fn chercher(db: &ObrainDB, requetes: &[Vec<f32>]) -> Vec<Vec<(u64, f32)>> {
    requetes
        .iter()
        .map(|q| {
            db.vector_search("Doc", "emb", q, K, None, None)
                .expect("vector_search")
                .into_iter()
                .map(|(id, d)| (id.as_u64(), d))
                .collect()
        })
        .collect()
}

fn zone(dir: &Path, niveau: u8) -> std::path::PathBuf {
    dir.join(nom_d_index(
        &format!("substrate.tier{niveau}."),
        "Doc",
        "emb",
    ))
}

/// Base peuplée, index créé, fermée proprement. Rend les résultats de
/// référence sur `requetes`.
fn base_de_depart(dir: &Path, corpus: &[Vec<f32>], requetes: &[Vec<f32>]) -> Vec<Vec<(u64, f32)>> {
    let db = ouvrir(dir);
    ecrire(&db, corpus);
    db.create_vector_index("Doc", "emb", Some(D), Some("cosine"), None, None)
        .expect("create_vector_index");
    assert_eq!(
        db.nb_index_vectoriel_persistes(),
        1,
        "l'index est persiste des sa creation"
    );
    let reference = chercher(&db, requetes);
    db.close().expect("close");
    for niveau in 0..3 {
        assert!(
            zone(dir, niveau).is_file(),
            "zone {} absente apres fermeture",
            zone(dir, niveau).display()
        );
    }
    assert!(
        !dir.join(nom_d_index("substrate.vecproj.", "Doc", "emb"))
            .exists(),
        "pas de zone de projection pour une dimension <= 384 (identite)"
    );
    reference
}

#[test]
fn reouverture_sans_ecriture_charge_l_index_sans_le_reconstruire() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ, 3);
    let (corpus, requetes) = tout.split_at(N);
    let reference = base_de_depart(&dir, corpus, requetes);

    let db = ouvrir(&dir);
    assert_eq!(
        db.nb_index_vectoriel_charges(),
        0,
        "rien n'est charge avant la premiere recherche"
    );
    let obtenu = chercher(&db, requetes);
    assert_eq!(
        obtenu, reference,
        "memes top-10 (identifiants ET scores) qu'avant la fermeture"
    );
    assert_eq!(
        db.nb_index_vectoriel_charges(),
        1,
        "l'index vient de ses zones"
    );
    assert_eq!(
        db.nb_index_vectoriel_reconstruits(),
        0,
        "aucune reconstruction"
    );
    // Une seconde recherche ne recharge rien : l'index est au registre.
    let _ = chercher(&db, &requetes[..1]);
    assert_eq!(db.nb_index_vectoriel_charges(), 1);
}

#[test]
fn des_ecritures_par_l_api_rendent_l_index_a_jour_et_persistable() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ + 40, 5);
    let (corpus, reste) = tout.split_at(N);
    let (requetes, nouveaux) = reste.split_at(NQ);
    base_de_depart(&dir, corpus, requetes);

    // Réouverture : des écritures AVANT toute recherche. Le registre est vide, l'index
    // persisté ne les a pas vues : il les relit quand la première recherche le charge.
    let ids_avant: Vec<NodeId>;
    {
        let db = ouvrir(&dir);
        ids_avant = ecrire(&db, &nouveaux[..30]);
        let hits = db
            .vector_search("Doc", "emb", &nouveaux[0], 1, None, None)
            .unwrap();
        assert_eq!(
            hits[0].0, ids_avant[0],
            "le noeud ecrit avant la recherche est retrouve"
        );
        assert_eq!(db.nb_index_vectoriel_charges(), 1);
        assert_eq!(db.nb_index_vectoriel_reconstruits(), 0);
        // Des écritures APRÈS : l'index en mémoire est entretenu par l'API.
        let ids_apres = ecrire(&db, &nouveaux[30..]);
        let hits = db
            .vector_search("Doc", "emb", &nouveaux[35], 1, None, None)
            .unwrap();
        assert_eq!(hits[0].0, ids_apres[5]);
        db.close().expect("close");
        // Peu de choses ont changé : les zones restent, et la réouverture les complète.
        assert_eq!(db.nb_index_vectoriel_persistes(), 0);
    }
    {
        let db = ouvrir(&dir);
        let hits = db
            .vector_search("Doc", "emb", &nouveaux[35], 1, None, None)
            .unwrap();
        assert_eq!(
            hits[0].0.as_u64(),
            ids_avant[0].as_u64() + 35,
            "le dernier ecrit est retrouve"
        );
        assert_eq!(
            db.nb_index_vectoriel_charges(),
            1,
            "charge, puisque l'index avait tout vu"
        );
        assert_eq!(db.nb_index_vectoriel_reconstruits(), 0);
    }
}

#[test]
fn une_ecriture_gql_est_vue_par_l_index_puis_persistee_et_rechargee() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ, 7);
    let (corpus, requetes) = tout.split_at(N);
    base_de_depart(&dir, corpus, requetes);

    // GQL `SET` n'emprunte pas l'API du moteur (défaut corrigé par T5) : c'est
    // l'observateur du store qui entretient l'index. Les deux compteurs
    // coïncident, l'index est persisté À JOUR à la fermeture et rechargé tel
    // quel — jamais périmé, jamais reconstruit pour rien.
    let cible: Vec<f32> = {
        let mut v = vec![0f32; D];
        v[0] = 1.0;
        v
    };
    let litteral = cible
        .iter()
        .map(|x| format!("{x:.1}"))
        .collect::<Vec<_>>()
        .join(", ");
    {
        let db = ouvrir(&dir);
        let _ = chercher(&db, &requetes[..1]);
        assert_eq!(db.nb_index_vectoriel_charges(), 1);
        db.execute(&format!("MATCH (n:Doc) SET n.emb = vector([{litteral}])"))
            .expect("SET vectoriel en GQL");
        db.close().expect("close");
    }
    {
        let db = ouvrir(&dir);
        let hits = db
            .vector_search("Doc", "emb", &cible, K, None, None)
            .unwrap();
        assert_eq!(
            db.nb_index_vectoriel_charges(),
            1,
            "l'index a vu l'ecriture GQL : persiste a jour, recharge"
        );
        assert_eq!(
            db.nb_index_vectoriel_reconstruits(),
            0,
            "aucune reconstruction"
        );
        assert_eq!(hits.len(), K);
        for (_, distance) in &hits {
            assert!(
                *distance < 1e-3,
                "tous les vecteurs valent la cible : distance attendue ~0, obtenu {distance}"
            );
        }
    }
}

/// Une session qui n'écrit aucun vecteur ne réécrit pas l'index : ses zones changent de date
/// (obrain#731).
#[test]
fn un_index_que_rien_ne_change_ne_se_reecrit_pas() {
    let td = tempfile::tempdir().unwrap();
    let requetes = structures(NQ, 12);
    let reference = base_de_depart(td.path(), &structures(N, 11), &requetes);
    for tour in 0..4 {
        let db = ouvrir(td.path());
        assert_eq!(chercher(&db, &requetes), reference, "tour {tour}");
        assert_eq!(db.nb_index_vectoriel_charges(), 1, "tour {tour}");
        if tour % 2 == 0 {
            db.session().execute("CREATE (:Autre {vu: true})").unwrap();
        }
        db.close().unwrap();
        assert_eq!(db.nb_index_vectoriel_persistes(), 0, "tour {tour}");
    }
}

/// Écriture partagée : l'index de celui qui ferme contient les vecteurs de l'autre.
#[test]
fn en_ecriture_partagee_l_index_se_garde_a_la_fermeture() {
    use obrain_core::graph::traits::GraphStoreMut as _;
    let td = tempfile::tempdir().unwrap();
    let requetes = structures(NQ, 14);
    base_de_depart(td.path(), &structures(N, 13), &requetes);
    let db = ObrainDB::open_shared_write(td.path()).unwrap();
    chercher(&db, &requetes[..1]);
    let autre = obrain_substrate::SubstrateStore::open_shared_write(td.path()).unwrap();
    let ajouts: Vec<NodeId> = (requetes.iter())
        .map(|v| {
            let id = autre.create_node(&["Doc"]);
            autre.set_node_property(id, "emb", Value::Vector(v.clone().into()));
            id
        })
        .collect();
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open_shared_write(td.path()).unwrap();
    for (trouves, ajoute) in chercher(&db, &requetes).iter().zip(&ajouts) {
        assert_eq!(trouves[0].0, ajoute.as_u64());
    }
    assert_eq!(db.nb_index_vectoriel_charges(), 1);
    assert_eq!(db.nb_index_vectoriel_reconstruits(), 0);
}

/// La première recherche lit l'index pendant qu'un autre fil écrit : rien ne lui échappe.
#[test]
fn ce_qui_s_ecrit_pendant_la_lecture_de_l_index_se_trouve() {
    let td = tempfile::tempdir().unwrap();
    let tout = structures(N + 300, 16);
    let (corpus, ajouts) = tout.split_at(N);
    base_de_depart(td.path(), corpus, &corpus[..1]);
    for lot in ajouts.chunks(20) {
        let db = ouvrir(td.path());
        let ecrits = std::thread::scope(|fils| {
            let ecrits = fils.spawn(|| ecrire(&db, lot));
            fils.spawn(|| chercher(&db, &corpus[..1]));
            ecrits.join().unwrap()
        });
        let premiers = chercher(&db, lot);
        let premiers: Vec<u64> = premiers.iter().map(|trouves| trouves[0].0).collect();
        let attendus: Vec<u64> = ecrits.iter().map(|id| id.as_u64()).collect();
        assert_eq!(premiers, attendus);
        assert_eq!(db.nb_index_vectoriel_charges(), 1);
        db.close().unwrap();
    }
}

/// Une permutation des places renomme tous les nœuds : l'index la suit.
#[test]
fn l_index_suit_une_permutation_des_places() {
    let td = tempfile::tempdir().unwrap();
    let corpus = structures(N, 15);
    let db = ouvrir(td.path());
    let noeuds = ecrire(&db, &corpus);
    for (rang, id) in noeuds.iter().enumerate() {
        db.set_node_property(*id, "rang", Value::from(rang as i64));
        // Les places se rangent par degré sortant.
        for k in 0..rang % 13 {
            db.create_edge(*id, noeuds[(rang + k + 1) % N], "R");
        }
    }
    db.create_vector_index("Doc", "emb", Some(D), Some("cosine"), None, None)
        .unwrap();
    let rangs = |db: &ObrainDB| -> Vec<Value> {
        let premiers = chercher(db, &corpus);
        let rang = |id: u64| db.get_node(NodeId(id))?.get_property("rang").cloned();
        (premiers.iter())
            .map(|trouves| rang(trouves[0].0).unwrap())
            .collect()
    };
    let attendus: Vec<Value> = (0..N as i64).map(Value::from).collect();
    assert_eq!(rangs(&db), attendus);
    let places = |db: &ObrainDB| -> Vec<Option<Value>> {
        let rang = |id: &NodeId| db.get_node(*id)?.get_property("rang").cloned();
        noeuds.iter().map(rang).collect()
    };
    let avant = places(&db);
    db.substrate_handle()
        .unwrap()
        .repermuter_par_hilbert(8, 64)
        .unwrap();
    assert_ne!(
        places(&db),
        avant,
        "rien n'a bougé : le test ne prouve rien"
    );
    assert_eq!(rangs(&db), attendus);
    db.close().unwrap();
    drop(db);
    assert_eq!(rangs(&ouvrir(td.path())), attendus);
}

#[test]
fn une_zone_corrompue_fait_reconstruire_avec_les_memes_resultats() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ, 9);
    let (corpus, requetes) = tout.split_at(N);
    let reference = base_de_depart(&dir, corpus, requetes);

    // Un octet du payload de tier0 bascule : CRC faux.
    {
        let chemin = zone(&dir, 0);
        let mut octets = std::fs::read(&chemin).unwrap();
        octets[64 + 8] ^= 0xFF;
        std::fs::write(&chemin, octets).unwrap();
    }
    let db = ouvrir(&dir);
    let obtenu = chercher(&db, requetes);
    assert_eq!(
        obtenu, reference,
        "reconstruit depuis la colonne : memes resultats"
    );
    assert_eq!(db.nb_index_vectoriel_charges(), 0);
    assert_eq!(db.nb_index_vectoriel_reconstruits(), 1);
    assert!(
        db.nb_index_vectoriel_persistes() >= 1,
        "reecrit apres reconstruction"
    );
    db.close().unwrap();

    // Et la réouverture suivante charge ce qui vient d'être réécrit.
    let db = ouvrir(&dir);
    assert_eq!(chercher(&db, requetes), reference);
    assert_eq!(db.nb_index_vectoriel_charges(), 1);
    assert_eq!(db.nb_index_vectoriel_reconstruits(), 0);
}

#[test]
fn une_zone_absente_fait_reconstruire() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ, 13);
    let (corpus, requetes) = tout.split_at(N);
    let reference = base_de_depart(&dir, corpus, requetes);
    std::fs::remove_file(zone(&dir, 1)).unwrap();

    let db = ouvrir(&dir);
    assert_eq!(chercher(&db, requetes), reference);
    assert_eq!(db.nb_index_vectoriel_charges(), 0);
    assert_eq!(db.nb_index_vectoriel_reconstruits(), 1);
}

#[test]
fn drop_vector_index_retire_les_zones() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(60, 17);
    let db = ouvrir(&dir);
    ecrire(&db, &tout);
    db.create_vector_index("Doc", "emb", Some(D), Some("cosine"), None, None)
        .unwrap();
    assert!(zone(&dir, 0).is_file());
    assert!(db.drop_vector_index("Doc", "emb"));
    for niveau in 0..3 {
        assert!(
            !zone(&dir, niveau).exists(),
            "zone {niveau} encore presente apres drop"
        );
    }
    db.close().unwrap();
    let db = ouvrir(&dir);
    assert!(
        db.vector_search("Doc", "emb", &tout[0], 1, None, None)
            .is_err(),
        "plus d'index : la recherche le dit"
    );
}

/// Mesure (pas un verdict) : temps de CHARGEMENT depuis les zones contre
/// temps de RECONSTRUCTION depuis la colonne, pour `OBRAIN_MESURE_REOUVERTURE`
/// vecteurs 64-d. Sans la variable, le test écrit une ligne et rend Ok —
/// jamais `#[ignore]`. À lire en `--release --nocapture`, machine calme.
#[test]
fn mesure_chargement_contre_reconstruction() {
    let Some(n) = std::env::var("OBRAIN_MESURE_REOUVERTURE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    else {
        println!(
            "mesure_chargement_contre_reconstruction : OBRAIN_MESURE_REOUVERTURE absent — rien à mesurer."
        );
        return;
    };
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let corpus = structures(n, 21);
    let q = corpus[0].clone();
    {
        let db = ouvrir(&dir);
        let debut = std::time::Instant::now();
        ecrire(&db, &corpus);
        let t_ecriture = debut.elapsed();
        let debut = std::time::Instant::now();
        db.create_vector_index("Doc", "emb", Some(D), Some("cosine"), None, None)
            .unwrap();
        let t_construction = debut.elapsed();
        println!(
            "N = {n} : ecriture {t_ecriture:?}, construction + persistance {t_construction:?}"
        );
        db.close().unwrap();
    }
    // Chargement.
    let t_chargement = {
        let db = ouvrir(&dir);
        let debut = std::time::Instant::now();
        let _ = db.vector_search("Doc", "emb", &q, K, None, None).unwrap();
        let t = debut.elapsed();
        assert_eq!(db.nb_index_vectoriel_charges(), 1);
        db.close().unwrap();
        t
    };
    // Reconstruction (zone tier1 retirée).
    std::fs::remove_file(zone(&dir, 1)).unwrap();
    let t_reconstruction = {
        let db = ouvrir(&dir);
        let debut = std::time::Instant::now();
        let _ = db.vector_search("Doc", "emb", &q, K, None, None).unwrap();
        let t = debut.elapsed();
        assert_eq!(db.nb_index_vectoriel_reconstruits(), 1);
        t
    };
    println!(
        "N = {n} : chargement {t_chargement:?} contre reconstruction {t_reconstruction:?} (rapport {:.1}x)",
        t_reconstruction.as_secs_f64() / t_chargement.as_secs_f64().max(1e-9)
    );
}

/// Un checkpoint tronque le WAL : sa position repasse par celle de la dernière fermeture. Un
/// arrêt brutal à ce moment laisse des zones d'avant, que rien ne doit prendre pour à jour. Ce
/// qui leur manque se relit, bien que le WAL ait été tronqué.
#[test]
fn un_index_d_avant_le_checkpoint_se_complete_apres_un_arret_brutal() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let morte = td.path().join("morte");
    let tout = structures(N + NQ, 5);
    let (corpus, requetes) = tout.split_at(N);
    let tronquer = |db: &ObrainDB| {
        let store = db.substrate_handle().expect("base sur disque");
        store.definir_seuil_checkpoint(1);
        store.checkpoint_si_wal_trop_gros();
    };
    base_de_depart(&dir, corpus, requetes);
    {
        let db = ouvrir(&dir);
        chercher(&db, requetes);
        tronquer(&db);
        db.close().expect("close");
    }
    let db = ouvrir(&dir);
    // Même nombre de nœuds, autres vecteurs : le corpus à l'envers.
    for (id, v) in db.store().node_ids().iter().zip(corpus.iter().rev()) {
        db.set_node_property(*id, "emb", Value::Vector(v.clone().into()));
    }
    tronquer(&db);
    std::fs::create_dir(&morte).unwrap();
    for f in std::fs::read_dir(&dir).unwrap() {
        let f = f.unwrap();
        if f.file_type().unwrap().is_file() {
            std::fs::copy(f.path(), morte.join(f.file_name())).unwrap();
        }
    }
    let relue = ouvrir(&morte);
    assert_eq!(chercher(&relue, requetes), chercher(&db, requetes));
    assert_eq!(relue.nb_index_vectoriel_charges(), 1);
}

/// Une version antérieure nommait les zones `substrate.tier0.Doc.emb`, le même fichier que pour
/// l'étiquette `doc` là où la casse ne compte pas : elles sont refaites sous leur nom, et les
/// anciennes s'en vont.
#[test]
fn des_zones_a_l_ancien_nom_sont_refaites_puis_retirees() {
    let td = tempfile::tempdir().expect("tempdir");
    let dir = td.path().join("base");
    let tout = structures(N + NQ, 9);
    let (corpus, requetes) = tout.split_at(N);
    let reference = base_de_depart(&dir, corpus, requetes);
    let ancienne = |niveau: u8| dir.join(format!("substrate.tier{niveau}.Doc.emb"));
    for niveau in 0..3 {
        std::fs::rename(zone(&dir, niveau), ancienne(niveau)).unwrap();
    }
    let db = ouvrir(&dir);
    assert_eq!(chercher(&db, requetes), reference);
    db.close().expect("close");
    for niveau in 0..3 {
        assert!(zone(&dir, niveau).is_file(), "palier {niveau} refait");
        assert!(!ancienne(niveau).exists(), "ancien palier {niveau} retiré");
    }
}
