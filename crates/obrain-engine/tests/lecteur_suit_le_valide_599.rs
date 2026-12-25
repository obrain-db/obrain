//! Une poignée en lecture seule, ouverte sous un écrivain partagé vivant, ne sert
//! que des nœuds et des relations VALIDÉS, et ses comptes disent la même chose que
//! ses lectures (obrain#599).
#![cfg(feature = "cypher")]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use obrain_engine::ObrainDB;

fn creer(chemin: &Path) {
    drop(ObrainDB::open_substrate(chemin).expect("création"));
}

fn cypher(db: &ObrainDB, q: &str) -> usize {
    db.session().execute_cypher(q).unwrap().rows.len()
}

fn compte(db: &ObrainDB, q: &str) -> i64 {
    db.session().execute_cypher(q).unwrap().rows[0][0]
        .as_int64()
        .unwrap()
}

/// Tout ce qui compte des `:Live`, d'une seule poignée.
fn vues(db: &ObrainDB) -> [usize; 4] {
    [
        db.node_count(),
        cypher(db, "MATCH (n:Live) RETURN n.n"),
        compte(db, "MATCH (n:Live) RETURN count(n)") as usize,
        compte(db, "MATCH (n) RETURN count(n)") as usize,
    ]
}

/// `avec_checkpoint` : WAL vide à l'ouverture du lecteur (il n'écrit aucune zone)
/// ou non (son rejeu en fige des pages). Les deux régimes de l'issue.
fn sequence(avec_checkpoint: bool, annuler: bool) {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("seq");
    creer(&chemin);
    let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
    let mut s = ecrivain.session();
    for i in 0..10 {
        s.execute_cypher(&format!("CREATE (:Live {{n: {i}}})"))
            .unwrap();
    }
    if avec_checkpoint {
        ecrivain.checkpoint().unwrap();
    }
    let r1 = ObrainDB::open_read_only(&chemin).unwrap();
    assert_eq!(vues(&r1), [10; 4]);

    s.begin_transaction().unwrap();
    s.execute_cypher("CREATE (:Live {n: 100})").unwrap();
    assert_eq!(vues(&r1), [10; 4], "nœud non validé servi");
    let r2 = ObrainDB::open_read_only(&chemin).unwrap();
    assert_eq!(vues(&r2), [10; 4], "nœud non validé servi à l'ouverture");
    if annuler {
        s.rollback().unwrap();
        assert_eq!(vues(&r1), [10; 4], "nœud annulé servi");
        assert_eq!(vues(&r2), [10; 4], "nœud annulé servi");
    } else {
        s.commit().unwrap();
    }
    let valides = if annuler { 10 } else { 11 };
    let r3 = ObrainDB::open_read_only(&chemin).unwrap();
    assert_eq!(vues(&r3), [valides; 4]);
    // Une poignée déjà ouverte suit, ou en reste à une page figée : dans les deux
    // cas ses quatre vues s'accordent et n'excèdent jamais le validé.
    for (nom, r) in [("r1", &r1), ("r2", &r2)] {
        let v = vues(r);
        assert!(
            v.iter().all(|x| *x == v[0]),
            "{nom} : vues en désaccord {v:?}"
        );
        assert!((10..=valides).contains(&v[0]), "{nom} : {v:?}");
    }
    if avec_checkpoint {
        assert_eq!(vues(&r1), [valides; 4], "r1 n'a rien figé, il suit");
    }

    // Le WAL part, l'emplacement annulé ne revient pas.
    ecrivain.checkpoint().unwrap();
    s.execute_cypher("CREATE (:Live {n: 200})").unwrap();
    for (nom, r) in [("r1", &r1), ("r2", &r2), ("r3", &r3)] {
        let v = vues(r);
        assert!(
            v.iter().all(|x| *x == v[0]),
            "{nom} : vues en désaccord {v:?}"
        );
        assert!((10..=valides + 1).contains(&v[0]), "{nom} : {v:?}");
        assert_eq!(
            cypher(r, "MATCH (n:Live) WHERE n.n = 100 RETURN n"),
            usize::from(!annuler && v[0] > 10),
            "{nom}"
        );
    }
}

#[test]
fn wal_vide_a_l_ouverture_puis_annulation() {
    sequence(true, true);
}

#[test]
fn wal_vide_a_l_ouverture_puis_validation() {
    sequence(true, false);
}

#[test]
fn wal_plein_a_l_ouverture_puis_annulation() {
    sequence(false, true);
}

#[test]
fn wal_plein_a_l_ouverture_puis_validation() {
    sequence(false, false);
}

/// Un lecteur ouvert AVANT l'écrivain : aucun registre à suivre à ce moment-là.
#[test]
fn lecteur_ouvert_avant_l_ecrivain() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("avant");
    {
        let db = ObrainDB::open_substrate(&chemin).unwrap();
        db.session()
            .execute_cypher("CREATE (:Live {n: 0})")
            .unwrap();
    }
    let r = ObrainDB::open_read_only(&chemin).unwrap();
    let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
    let mut s = ecrivain.session();
    s.begin_transaction().unwrap();
    s.execute_cypher("CREATE (:Live {n: 1})").unwrap();
    assert_eq!(vues(&r), [1; 4]);
    s.commit().unwrap();
    let v = vues(&r);
    assert!(v.iter().all(|x| *x == v[0]), "{v:?}");
}

/// Ouvert sur un WAL non vide et sans écrivain, le lecteur l'a rejoué dans des pages
/// à lui. Un écrivain arrive : le lecteur le suit, sans lire à moitié les
/// enregistrements à cheval sur deux pages (40 octets par nœud, 36 par relation).
#[test]
fn des_pages_figees_a_l_ouverture_sont_rendues() {
    const BASE: &str = "OBRAIN_599_GEL";
    if let Some(chemin) = std::env::var_os(BASE) {
        // Un écrivain qui disparaît sans fermer : ses créations restent dans le WAL.
        let ecrivain = ObrainDB::open_shared_write(chemin).unwrap();
        let s = ecrivain.session();
        for i in 0..150 {
            s.execute_cypher(&format!("CREATE (:Live {{n: {i}}})-[:R]->(:Autre)"))
                .unwrap();
        }
        std::process::exit(0);
    }
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("gel");
    creer(&chemin);
    let mort = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["des_pages_figees_a_l_ouverture_sont_rendues", "--exact"])
        .env(BASE, &chemin)
        .stdout(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(mort.success());
    assert!(
        std::fs::metadata(chemin.join("substrate.wal"))
            .unwrap()
            .len()
            > 0
    );
    let r = ObrainDB::open_read_only(&chemin).unwrap();
    let compter = |r: &ObrainDB| {
        [
            compte(r, "MATCH (n:Live) RETURN count(n)") as usize,
            cypher(r, "MATCH (n:Live) RETURN n.n"),
            cypher(r, "MATCH (n:Live) WHERE n.n >= 0 RETURN n.n"),
            cypher(r, "MATCH (n:Live)-[:R]->(b:Autre) RETURN b"),
            cypher(r, "MATCH (b:Autre)<-[:R]-(n:Live) RETURN n.n"),
            r.edge_count(),
        ]
    };
    assert_eq!(compter(&r), [150; 6]);
    let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
    let s = ecrivain.session();
    for i in 150..700 {
        s.execute_cypher(&format!("CREATE (:Live {{n: {i}}})-[:R]->(:Autre)"))
            .unwrap();
        if i % 50 == 0 {
            assert_eq!(compter(&r), [i + 1; 6]);
        }
    }
    assert_eq!(compter(&r), [700; 6]);
}

/// Plus d'un bloc d'allocation : la poignée suit au-delà de ce qui était réservé.
#[test]
fn la_poignee_suit_au_dela_du_bloc_reserve() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("blocs");
    creer(&chemin);
    let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
    let s = ecrivain.session();
    s.execute_cypher("CREATE (:Live {n: 0})").unwrap();
    ecrivain.checkpoint().unwrap();
    let r = ObrainDB::open_read_only(&chemin).unwrap();
    assert_eq!(vues(&r), [1; 4]);
    s.execute_cypher("UNWIND range(1, 5000) AS i CREATE (:Live {n: i})")
        .unwrap();
    assert_eq!(vues(&r), [5001; 4]);
    assert_eq!(cypher(&r, "MATCH (n:Live) WHERE n.n = 4999 RETURN n"), 1);
}

/// Des noms que le lecteur ne connaissait pas à son ouverture : étiquette, clé,
/// type de relation. Avec et sans checkpoint entre l'écriture et la lecture (le
/// segment de WAL qui les portait est alors parti sans que le lecteur l'ait lu).
#[test]
fn des_noms_internes_apres_l_ouverture() {
    for tronquer in [false, true] {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("noms");
        creer(&chemin);
        let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
        let s = ecrivain.session();
        s.execute_cypher("CREATE (:Live {n: 0})").unwrap();
        ecrivain.checkpoint().unwrap();
        let r = ObrainDB::open_read_only(&chemin).unwrap();
        assert_eq!(vues(&r), [1; 4]);
        assert_eq!(compte(&r, "MATCH (:Neuf)<-[x]-() RETURN count(x)"), 0);
        s.execute_cypher(
            "MATCH (a:Live) UNWIND range(1, 600) AS i \
             CREATE (a)-[:LIE {poids: i}]->(:Neuf {cle: 'c' + toString(i)})",
        )
        .unwrap();
        if tronquer {
            ecrivain.checkpoint().unwrap();
        }
        let contexte = format!("tronquer = {tronquer}");
        assert_eq!(r.node_count(), 601, "{contexte}");
        assert_eq!(r.edge_count(), 600, "{contexte}");
        assert_eq!(cypher(&r, "MATCH (n:Neuf) RETURN n.cle"), 600, "{contexte}");
        assert_eq!(
            cypher(&r, "MATCH (n:Neuf) WHERE n.cle = 'c599' RETURN n"),
            1,
            "{contexte}"
        );
        assert_eq!(cypher(&r, "MATCH (n:Neuf {cle: 'c599'}) RETURN n"), 1);
        assert_eq!(
            cypher(
                &r,
                "MATCH (:Live)-[x:LIE]->(b) WHERE x.poids > 0 RETURN b.cle"
            ),
            600,
            "{contexte}"
        );
        assert_eq!(
            cypher(
                &r,
                "MATCH (b:Neuf {cle: 'c7'})<-[x:LIE]-(a) RETURN a.n, x.poids"
            ),
            1,
            "{contexte}"
        );
        assert_eq!(
            compte(&r, "MATCH (a:Live) RETURN count { (a)-[:LIE]->() }"),
            600,
            "{contexte}"
        );
    }
}

#[test]
fn une_relation_non_validee_n_est_ni_parcourue_ni_comptee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("aretes");
    creer(&chemin);
    let ecrivain = ObrainDB::open_shared_write(&chemin).unwrap();
    let mut s = ecrivain.session();
    s.execute_cypher("CREATE (a:P {n: 1})-[:R {v: 1}]->(b:P {n: 2})")
        .unwrap();
    ecrivain.checkpoint().unwrap();
    let r = ObrainDB::open_read_only(&chemin).unwrap();
    let relations = |r: &ObrainDB| {
        [
            r.edge_count(),
            cypher(r, "MATCH (:P)-[x:R]->(:P) RETURN x.v"),
            cypher(r, "MATCH (:P)<-[x:R]-(:P) RETURN x.v"),
            compte(r, "MATCH ()-[x:R]->() RETURN count(x)") as usize,
            compte(r, "MATCH (a:P {n: 1}) RETURN count { (a)-[:R]->() }") as usize,
            compte(r, "MATCH (a:P {n: 1}) RETURN size([(a)-->(b) | b])") as usize,
        ]
    };
    assert_eq!(relations(&r), [1; 6]);
    s.begin_transaction().unwrap();
    s.execute_cypher("MATCH (a:P {n: 1}), (b:P {n: 2}) CREATE (a)-[:R {v: 2}]->(b)")
        .unwrap();
    assert_eq!(relations(&r), [1; 6], "relation non validée servie");
    s.rollback().unwrap();
    assert_eq!(relations(&r), [1; 6], "relation annulée servie");
    s.begin_transaction().unwrap();
    s.execute_cypher("MATCH (a:P {n: 1}), (b:P {n: 2}) CREATE (a)-[:R {v: 3}]->(b)")
        .unwrap();
    s.commit().unwrap();
    assert_eq!(relations(&r), [2; 6], "relation validée non servie");
}

/// Un écrivain qui n'écrit que par transactions tenues ouvertes, avec un checkpoint
/// tous les dix ; la moitié est annulée. Un lecteur gardé et des lecteurs rouverts :
/// aucun compte n'excède ce qui a commencé à être validé, aucun ne recule.
#[test]
fn sous_charge_ni_non_valide_ni_recul() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("charge");
    creer(&chemin);
    let ecrivain = Arc::new(ObrainDB::open_shared_write(&chemin).unwrap());
    let fini = Arc::new(AtomicBool::new(false));
    // `commences` avance AVANT le COMMIT, `acquittes` après.
    let commences = Arc::new(AtomicUsize::new(0));
    let acquittes = Arc::new(AtomicUsize::new(0));
    let fil = {
        let (ecrivain, fini, commences, acquittes) = (
            Arc::clone(&ecrivain),
            Arc::clone(&fini),
            Arc::clone(&commences),
            Arc::clone(&acquittes),
        );
        std::thread::spawn(move || {
            let mut s = ecrivain.session();
            let mut i = 0;
            while !fini.load(Ordering::Relaxed) {
                s.begin_transaction().unwrap();
                s.execute_cypher(&format!("CREATE (:Live {{n: {i}}})"))
                    .unwrap();
                std::thread::sleep(std::time::Duration::from_micros(500));
                if i % 2 == 0 {
                    commences.fetch_add(1, Ordering::SeqCst);
                    s.commit().unwrap();
                    acquittes.fetch_add(1, Ordering::SeqCst);
                } else {
                    s.rollback().unwrap();
                }
                i += 1;
                if i % 10 == 0 {
                    ecrivain.checkpoint().unwrap();
                }
            }
        })
    };
    let garde = ObrainDB::open_read_only(&chemin).unwrap();
    let (mut dernier_garde, mut dernier_rouvert) = (0, 0);
    for tour in 0..400 {
        let plancher = acquittes.load(Ordering::SeqCst);
        let rouvert = ObrainDB::open_read_only(&chemin).unwrap();
        let (a, b) = (
            rouvert.node_count(),
            cypher(&rouvert, "MATCH (n:Live) RETURN n.n"),
        );
        let g = garde.node_count();
        let plafond = commences.load(Ordering::SeqCst);
        assert!(plancher <= a, "tour {tour} : {a} lus, {plancher} acquittés");
        assert!(a <= b && b <= plafond, "tour {tour} : {a} {b} > {plafond}");
        assert!(
            a >= dernier_rouvert,
            "tour {tour} : {a} après {dernier_rouvert}"
        );
        assert!(
            g >= dernier_garde && g <= plafond,
            "tour {tour} : gardé {g}"
        );
        dernier_rouvert = b;
        dernier_garde = g;
    }
    fini.store(true, Ordering::Relaxed);
    fil.join().unwrap();
    assert_eq!(garde.node_count(), acquittes.load(Ordering::SeqCst));
}

/// Le même contrat entre DEUX PROCESSUS : l'écrivain est ce binaire, relancé.
#[test]
fn entre_deux_processus() {
    const BASE: &str = "OBRAIN_599_BASE";
    let attendre = |chemin: &Path| {
        let debut = std::time::Instant::now();
        while !chemin.exists() {
            assert!(
                debut.elapsed().as_secs() < 60,
                "{} attendu",
                chemin.display()
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    };
    if let Some(base) = std::env::var_os(BASE) {
        // L'écrivain : une étape par fichier demandé, un accusé par étape faite.
        let base = std::path::PathBuf::from(base);
        let ecrivain = ObrainDB::open_shared_write(base.join("db")).unwrap();
        let mut s = ecrivain.session();
        for etape in ["ouverte", "annulee", "rouverte", "validee"] {
            attendre(&base.join(format!("va_{etape}")));
            match etape {
                "ouverte" | "rouverte" => {
                    s.begin_transaction().unwrap();
                    s.execute_cypher("MATCH (a:Live {n: 0}) CREATE (a)-[:R]->(:Live {n: 1})")
                        .unwrap();
                }
                "annulee" => s.rollback().unwrap(),
                _ => s.commit().unwrap(),
            }
            std::fs::write(base.join(format!("fait_{etape}")), "").unwrap();
        }
        return;
    }
    let td = tempfile::tempdir().unwrap();
    {
        let db = ObrainDB::open_substrate(td.path().join("db")).unwrap();
        db.session()
            .execute_cypher("CREATE (:Live {n: 0})")
            .unwrap();
    }
    let mut enfant = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["entre_deux_processus", "--exact", "--nocapture"])
        .env(BASE, td.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let r = ObrainDB::open_read_only(td.path().join("db")).unwrap();
    for (etape, noeuds, aretes) in [
        ("ouverte", 1, 0),
        ("annulee", 1, 0),
        ("rouverte", 1, 0),
        ("validee", 2, 1),
    ] {
        std::fs::write(td.path().join(format!("va_{etape}")), "").unwrap();
        attendre(&td.path().join(format!("fait_{etape}")));
        assert_eq!(vues(&r), [noeuds; 4], "{etape}");
        assert_eq!(r.edge_count(), aretes, "{etape}");
        assert_eq!(
            cypher(&r, "MATCH (:Live)-[x]->(b) RETURN b.n"),
            aretes,
            "{etape}"
        );
    }
    assert!(enfant.wait().unwrap().success());
}
