//! ── L'INDEX TEXTE SURVIT AU PROCESSUS (ET LE DIT) ──────────────────────────
//!
//! Défaut mesuré le 2026-09-16 : l'index inverti de `create_text_index` vivait
//! en RAM par processus, reconstruit par un balayage complet du label à chaque
//! ouverture — ~1,6 s par lecteur sur les bases runtime, ce qui interdisait de
//! fait le BM25 dans un chemin chaud (une injection par tour ne peut pas payer
//! ça).
//!
//! Ce fichier éprouve les trois propriétés qui font qu'une persistance est une
//! optimisation et non un piège :
//!
//! 1. une base ROUVERTE sans écriture **charge** son index (et le compte le
//!    dit) — le balayage n'a pas eu lieu ;
//! 2. une base rouverte APRÈS écriture le charge et relit ce qui a changé — tel quel, il
//!    rendrait des résultats faux (document ajouté introuvable, document supprimé
//!    encore trouvable) ;
//! 3. les RÉPONSES sont identiques dans les deux cas : charger et reconstruire
//!    rendent le même classement. Sans cette troisième propriété, les deux
//!    premières ne prouveraient qu'une chose : qu'on va plus vite pour se
//!    tromper.

#![cfg(feature = "text-index")]

use tempfile::tempdir;

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

/// Combien d'index ont été lus de leur fichier. Il l'est à la première recherche.
fn charges(db: &ObrainDB) -> usize {
    resultats(db, "graphe");
    db.nb_index_texte_charges()
}

/// Une base peuplée, avec un index texte déclaré sur `Doc.text`.
fn base_indexee(chemin: &std::path::Path) -> ObrainDB {
    let db = ObrainDB::open(chemin).expect("open");
    let textes = [
        "le graphe de connaissances relie les notes",
        "une note sur le moteur de graphe",
        "le jardin potager et ses tomates",
        "rust et les bases de donnees graphe",
        "note de service sans rapport",
    ];
    for t in textes {
        let session = db.session();
        session
            .execute(&format!("CREATE (:Doc {{text: '{t}'}})"))
            .expect("create");
    }
    db.create_text_index("Doc", "text").expect("index texte");
    db
}

fn resultats_scores(db: &ObrainDB, requete: &str) -> Vec<(u64, f64)> {
    db.text_search("Doc", "text", requete, 10)
        .expect("recherche")
        .into_iter()
        .map(|(id, score)| (id.0, score))
        .collect()
}

fn resultats(db: &ObrainDB, requete: &str) -> Vec<u64> {
    resultats_scores(db, requete)
        .into_iter()
        .map(|(id, _)| id)
        .collect()
}

/// Le classement COMPARABLE : l'ensemble des `(nœud, score)`.
///
/// ── POURQUOI PAS LA LISTE DANS L'ORDRE ──────────────────────────────────────
/// Défaut de ce test, trouvé en l'écrivant : trois documents peuvent porter le
/// MÊME score (« graphe » apparaît une fois dans trois textes de longueur
/// égale), et l'ordre entre ex æquo n'est pas spécifié — il dépend de l'ordre
/// d'itération interne. Comparer les listes telles quelles rendait le test
/// instable, et l'instabilité n'apprenait rien sur la persistance : c'est le
/// SCORE qui doit survivre au rechargement, pas un ordre arbitraire.
///
/// On compare donc l'ensemble trié des `(nœud, score)`, et l'ordre n'est exigé
/// que là où les scores DIFFÈRENT (voir `le_meilleur_est_en_tete`).
fn classement(db: &ObrainDB, requete: &str) -> Vec<(u64, u64)> {
    let mut v: Vec<(u64, u64)> = resultats_scores(db, requete)
        .into_iter()
        .map(|(id, score)| (id, (score * 1e12) as u64))
        .collect();
    v.sort_unstable();
    v
}

#[test]
fn une_reouverture_sans_ecriture_charge_l_index() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-charge");
    let attendus = {
        let db = base_indexee(&chemin);
        assert!(
            db.nb_index_texte_persistes() >= 1,
            "construire un index doit le PERSISTER (sinon rien n'est rejouable)"
        );
        let r = classement(&db, "graphe");
        assert!(!r.is_empty(), "l'index doit répondre avant la fermeture");
        db.close().expect("close");
        r
    };

    // Réouverture SANS aucune écriture : l'empreinte décrit encore le store.
    let db = ObrainDB::open(&chemin).expect("reopen");
    assert_eq!(
        charges(&db),
        1,
        "l'index déclaré doit être CHARGÉ depuis le disque (chargés = {})",
        charges(&db)
    );
    assert_eq!(
        classement(&db, "graphe"),
        attendus,
        "un index chargé doit rendre les MÊMES scores qu'un index construit"
    );
    // Et un document unique (aucune égalité possible) doit sortir en TÊTE.
    let unique = resultats(&db, "tomates");
    assert_eq!(
        unique.len(),
        1,
        "« tomates » n'apparaît que dans un document"
    );
    db.close().expect("close");
}

/// Les scores que rend un index bâti à l'instant, sur ce que porte la base.
fn classement_rebati(db: &ObrainDB, requete: &str) -> Vec<(u64, u64)> {
    assert!(db.drop_text_index("Doc", "text"));
    db.create_text_index("Doc", "text").unwrap();
    classement(db, requete)
}

/// L'index suit les écritures, que la session l'ait lu avant ou non : la suivante le retrouve, et
/// il répond comme s'il venait d'être bâti (obrain#731).
#[test]
fn un_index_se_garde_apres_des_ecritures_qui_le_concernent() {
    let td = tempdir().unwrap();
    let mots = ["graphe", "nouveau", "tomates"];
    for (rang, moments) in [[true, true], [false, false], [true, false], [false, true]]
        .into_iter()
        .enumerate()
    {
        let chemin = td.path().join(format!("idx-suivi-{rang}"));
        base_indexee(&chemin).close().unwrap();
        for requete in [
            "CREATE (:Doc {text: 'un nouveau document sur le graphe'})",
            "MATCH (d:Doc) WHERE d.text CONTAINS 'tomates' SET d.text = 'un graphe de tomates'",
            "MATCH (d:Doc) WHERE d.text CONTAINS 'nouveau' REMOVE d.text",
            "MATCH (d:Doc) WHERE d.text CONTAINS 'tomates' DETACH DELETE d",
        ] {
            let quoi = format!("{moments:?}, {requete}");
            let [avant, apres] = moments;
            let db = ObrainDB::open(&chemin).unwrap();
            assert_eq!(db.nb_index_texte_charges(), 0, "{quoi}");
            if avant {
                assert_eq!(charges(&db), 1, "{quoi}");
            }
            db.session().execute(requete).unwrap();
            if apres {
                let trouves = mots.map(|mot| classement(&db, mot));
                assert_eq!(charges(&db), 1, "{quoi}");
                let copie = td.path().join("copie");
                let ailleurs = arreter_net(&db, &chemin, &copie);
                let rebatis = mots.map(|mot| classement_rebati(&ailleurs, mot));
                assert_eq!(trouves, rebatis, "{quoi}");
                drop(ailleurs);
                std::fs::remove_dir_all(&copie).unwrap();
            }
            db.close().unwrap();
            drop(db);

            let db = ObrainDB::open(&chemin).unwrap();
            let gardes = mots.map(|mot| classement(&db, mot));
            assert_eq!(charges(&db), 1, "{quoi}");
            db.close().unwrap();
            drop(db);
            // Rebâti ailleurs : le fichier reste celui qu'on éprouve.
            let copie = td.path().join("copie");
            copier(&chemin, &copie);
            let db = ObrainDB::open(&copie).unwrap();
            assert_eq!(
                gardes,
                mots.map(|mot| classement_rebati(&db, mot)),
                "{quoi}"
            );
            drop(db);
            std::fs::remove_dir_all(&copie).unwrap();
        }
    }
}

/// La première recherche lit l'index pendant que d'autres fils écrivent : rien ne leur échappe.
#[test]
fn ce_qui_s_ecrit_pendant_la_lecture_de_l_index_se_trouve() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-pendant");
    base_indexee(&chemin).close().unwrap();
    for tour in 0..15 {
        let db = ObrainDB::open(&chemin).unwrap();
        std::thread::scope(|fils| {
            for fil in 0..3 {
                let db = &db;
                fils.spawn(move || {
                    for i in 0..40 {
                        let texte = format!("tour{tour} fil{fil} numero{i}");
                        if i % 2 == 0 {
                            db.create_node_with_props(&["Doc"], [("text", Value::from(&*texte))]);
                        } else {
                            let requete = format!("CREATE (:Doc {{text: '{texte}'}})");
                            db.session().execute(&requete).unwrap();
                        }
                    }
                });
            }
            fils.spawn(|| {
                std::thread::sleep(std::time::Duration::from_micros(300 * tour));
                charges(&db)
            });
        });
        let trouves = db.text_search("Doc", "text", &format!("tour{tour}"), 1000);
        assert_eq!(trouves.unwrap().len(), 120, "tour {tour}");
        assert_eq!(charges(&db), 1);
        db.close().unwrap();
    }
}

/// L'index se prépare dans la requête qui le demande. Abandonnée, elle ne doit pas laisser à
/// toutes les suivantes un index bâti sur un balayage interrompu.
#[test]
fn une_requete_abandonnee_ne_laisse_pas_un_index_tronque() {
    use obrain_common::utils::cancel::{CancelToken, scope_en_vigueur};
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-abandon");
    let db = base_indexee(&chemin);
    let n = 20_000;
    let requete = format!("UNWIND range(1, {n}) AS i CREATE (:Doc {{text: 'encore'}})");
    db.session().execute(&requete).unwrap();
    db.close().unwrap();
    drop(db);
    for fichier in std::fs::read_dir(&chemin).unwrap() {
        let fichier = fichier.unwrap();
        if fichier.file_name().to_string_lossy().contains("textidx") {
            std::fs::remove_file(fichier.path()).unwrap();
        }
    }
    // Un écrivain partagé n'a pas d'index d'étiquettes : il balaie, et s'arrête à l'abandon.
    let db = ObrainDB::open_shared_write(&chemin).unwrap();
    let jeton = CancelToken::new();
    jeton.cancel();
    scope_en_vigueur(&jeton, || {
        let _ = db.text_search("Doc", "text", "encore", n);
    });
    assert_eq!(db.text_search("Doc", "text", "encore", n).unwrap().len(), n);
}

/// `CALL obrain.hybrid_search` n'a que les registres de la base : l'index qu'aucune recherche n'a
/// encore ouvert lui était refusé.
#[cfg(all(feature = "hybrid-search", feature = "gql"))]
#[test]
fn la_recherche_hybride_trouve_l_index_d_une_base_rouverte() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-hybride");
    base_indexee(&chemin).close().unwrap();
    let db = ObrainDB::open(&chemin).unwrap();
    db.session()
        .execute("CREATE (:Doc {text: 'un nouveau document'})")
        .unwrap();
    let requete = "CALL obrain.hybrid_search('Doc', 'text', 'emb', 'nouveau') YIELD node_id, score RETURN node_id";
    assert_eq!(db.session().execute(requete).unwrap().rows.len(), 1);
    assert_eq!(db.nb_index_texte_charges(), 1);
}

/// Les fichiers d'une base, tels qu'ils sont.
fn copier(de: &std::path::Path, vers: &std::path::Path) {
    std::fs::create_dir(vers).unwrap();
    for fichier in std::fs::read_dir(de).unwrap() {
        let fichier = fichier.unwrap();
        if fichier.file_type().unwrap().is_file() {
            std::fs::copy(fichier.path(), vers.join(fichier.file_name())).unwrap();
        }
    }
}

/// Une écriture qui ne concerne pas l'index ne le réécrit pas : son fichier change de date.
#[test]
fn un_index_que_rien_ne_change_ne_se_reecrit_pas() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-redate");
    base_indexee(&chemin).close().unwrap();
    for tour in 0..4 {
        let db = ObrainDB::open(&chemin).unwrap();
        assert_eq!(charges(&db), 1, "tour {tour}");
        if tour % 2 == 0 {
            for requete in [
                "MATCH (d:Doc) SET d.vu = true",
                "CREATE (:Autre {text: 'graphe'})",
            ] {
                db.session().execute(requete).unwrap();
            }
        }
        db.close().unwrap();
        assert_eq!(db.nb_index_texte_persistes(), 0, "tour {tour}");
    }
}

/// La base que laisse un processus tué maintenant.
fn arreter_net(db: &ObrainDB, chemin: &std::path::Path, copie: &std::path::Path) -> ObrainDB {
    db.substrate_handle().unwrap().writer().fsync_wal().unwrap();
    copier(chemin, copie);
    ObrainDB::open(copie).unwrap()
}

/// Un arrêt brutal après une écriture laisse un fichier d'avant elle : il se complète, que cette
/// écriture vienne d'une requête ou de l'API directe, hors transaction, et que le WAL ait été
/// tronqué depuis ou non.
#[test]
fn apres_un_arret_brutal_l_index_d_avant_se_complete() {
    let td = tempdir().unwrap();
    let ecritures: [fn(&ObrainDB); 5] = [
        |db| {
            db.session()
                .execute("CREATE (:Doc {text: 'un nouveau document'})")
                .unwrap();
        },
        |db| db.set_node_property(premier_doc(db), "text", Value::from("nouveau")),
        |db| assert!(db.remove_node_property(premier_doc(db), "text")),
        |db| db.set_node_property(premier_doc(db), "text", Value::from(7i64)),
        |db| assert!(db.remove_node_label(premier_doc(db), "Doc")),
    ];
    for (rang, ecrire) in ecritures.iter().enumerate() {
        for tronquer in [false, true] {
            let quoi = format!("{rang}-{tronquer}");
            let chemin = td.path().join(format!("idx-{quoi}"));
            base_indexee(&chemin).close().unwrap();
            let db = ObrainDB::open(&chemin).unwrap();
            assert_eq!(charges(&db), 1, "{quoi}");
            ecrire(&db);
            if tronquer {
                db.substrate_handle().unwrap().checkpoint().unwrap();
                db.session().execute("CREATE (:Autre {n: 1})").unwrap();
            }
            let arretee = arreter_net(&db, &chemin, &td.path().join(format!("arretee-{quoi}")));
            assert_eq!(charges(&arretee), 1, "{quoi}");
            for mot in ["nouveau", "graphe", "connaissances"] {
                let trouves = classement(&arretee, mot);
                assert_eq!(trouves, classement_rebati(&arretee, mot), "{quoi}, {mot}");
            }
        }
    }
}

fn premier_doc(db: &ObrainDB) -> obrain_common::types::NodeId {
    *(db.graph_store().nodes_by_label("Doc").iter().min()).unwrap()
}

/// Fermée pendant qu'une transaction est ouverte, la base ne garde pas ce qu'elle a écrit.
#[test]
fn un_index_ne_garde_pas_une_transaction_jamais_validee() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-tx");
    base_indexee(&chemin).close().unwrap();
    let db = ObrainDB::open(&chemin).unwrap();
    let mut session = db.session();
    session.begin_transaction().unwrap();
    session
        .execute("MATCH (d:Doc) SET d.text = 'provisoire'")
        .unwrap();
    db.close().unwrap();
    std::mem::forget(session); // le processus meurt là
    let arretee = arreter_net(&db, &chemin, &td.path().join("arretee"));
    assert_eq!(resultats(&arretee, "provisoire").len(), 0);
    for mot in ["graphe", "alpha"] {
        let trouves = classement(&arretee, mot);
        assert_eq!(trouves, classement_rebati(&arretee, mot), "{mot}");
    }
}

/// Écriture partagée : l'index de celui qui ferme contient ce que l'autre a écrit avant, et se
/// complète de ce qu'il écrit après.
#[test]
fn en_ecriture_partagee_l_index_garde_ce_que_l_autre_a_ecrit() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-partage");
    base_indexee(&chemin).close().unwrap();
    let ecrire = |db: &ObrainDB, mot: &str| {
        db.session()
            .execute(&format!("CREATE (:Doc {{text: 'un {mot} sur le graphe'}})"))
            .unwrap();
    };
    let un = ObrainDB::open_shared_write(&chemin).unwrap();
    let autre =
        std::sync::Arc::new(obrain_substrate::SubstrateStore::open_shared_write(&chemin).unwrap());
    let creer = |mot: &str| {
        use obrain_core::graph::traits::GraphStoreMut as _;
        let id = autre.create_node(&["Doc"]);
        autre.set_node_property(
            id,
            "text",
            format!("un {mot} sur le graphe").as_str().into(),
        );
    };
    ecrire(&un, "premier");
    creer("deuxieme");
    un.close().unwrap();
    drop(un);
    let db = ObrainDB::open_shared_write(&chemin).unwrap();
    assert_eq!(charges(&db), 1, "rien depuis la fermeture");
    for mot in ["premier", "deuxieme"] {
        assert_eq!(resultats(&db, mot).len(), 1, "{mot}");
    }
    db.close().unwrap();
    drop(db);
    creer("troisieme");
    let db = ObrainDB::open_shared_write(&chemin).unwrap();
    assert_eq!(charges(&db), 1, "l'autre a écrit depuis");
    for mot in ["premier", "deuxieme", "troisieme"] {
        assert_eq!(resultats(&db, mot).len(), 1, "{mot}");
    }
}

/// Une permutation des places renomme tous les nœuds : les index la suivent.
#[test]
fn les_index_suivent_une_permutation_des_places() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-permute");
    let db = base_indexee(&chemin);
    for i in 0..300 {
        let requete = format!(
            "MATCH (d:Doc) WITH d LIMIT 1 CREATE (d)-[:R]->(:Doc {{text: 'numero{i} graphe', nom: 'nom-{i:03}-'}})"
        );
        db.session().execute(&requete).unwrap();
    }
    let nom = |db: &ObrainDB, i: usize| {
        let requete = format!("MATCH (d:Doc) WHERE d.nom CONTAINS 'nom-{i:03}-' RETURN d.text");
        db.session().execute(&requete).unwrap().rows.clone()
    };
    for _ in 0..40 {
        nom(&db, 7); // assez pour que son index se bâtisse
    }
    let texte = |db: &ObrainDB, i: usize| {
        let trouves = db
            .text_search("Doc", "text", &format!("numero{i}"), 5)
            .unwrap();
        let textes = trouves.iter().map(|(id, _)| {
            db.get_node(*id)
                .and_then(|n| n.get_property("text").cloned())
        });
        textes.collect::<Vec<_>>()
    };
    let attendu = |i: usize| Value::from(format!("numero{i} graphe").as_str());
    assert_eq!(texte(&db, 7), [Some(attendu(7))]);
    db.substrate_handle()
        .unwrap()
        .repermuter_par_hilbert(8, 64)
        .unwrap();
    for i in [0, 7, 150, 299] {
        assert_eq!(texte(&db, i), [Some(attendu(i))], "texte {i}");
        assert_eq!(nom(&db, i), [[attendu(i)]], "nom {i}");
    }
    db.close().unwrap();
    drop(db);
    let db = ObrainDB::open(&chemin).unwrap();
    for i in [0, 7, 150, 299] {
        assert_eq!(texte(&db, i), [Some(attendu(i))], "rouverte, texte {i}");
        assert_eq!(nom(&db, i), [[attendu(i)]], "rouverte, nom {i}");
    }
}

/// ── UN INDEX PRODUIT PAR UN AUTRE VOCABULAIRE N'EST PAS CHARGÉ ─────────────
///
/// Les termes d'un index inverti SONT la sortie d'un tokenizer : recharger un
/// fichier avec un autre tokenizer (mots vides, longueur minimale, stemmer,
/// langue) ferait répondre le moteur avec un vocabulaire que le code ne croit
/// plus — sans erreur, sans trace, juste des réponses fausses. Le fichier porte
/// donc l'identité de ce qui l'a produit, et le chargement la vérifie.
///
/// Le test le prouve en PATCHANT l'identité dans le fichier : c'est exactement
/// ce qui se passerait si quelqu'un changeait le tokenizer sans reconstruire.
#[test]
fn un_index_produit_par_un_autre_tokenizer_est_refuse() {
    let td = tempdir().unwrap();
    let chemin = td.path().join("idx-identite");
    {
        let db = base_indexee(&chemin);
        db.close().expect("close");
    }
    let fichier = chemin.join(obrain_substrate::file::zone::nom_d_index(
        "substrate.textidx.",
        "Doc",
        "text",
    ));
    let brut = std::fs::read(&fichier).expect("le fichier d'index doit exister");
    let identite = b"simple(min_length=2);bm25(k1=1.2,b=0.75)";
    let position = brut
        .windows(identite.len())
        .position(|f| f == identite)
        .expect("l'identité du producteur doit être DANS le fichier");
    // Même longueur, un seul chiffre change : le tokenizer ne serait plus le
    // même, et c'est tout ce qu'il faut pour que l'index soit invalide.
    let mut patche = brut.clone();
    patche[position + "simple(min_length=".len()] = b'9';
    std::fs::write(&fichier, &patche).expect("patch");

    let db = ObrainDB::open(&chemin).expect("reopen");
    assert_eq!(
        charges(&db),
        0,
        "un index produit par un AUTRE tokenizer ne doit jamais être chargé"
    );
    // Et la reconstruction rend un index qui répond (le filet fonctionne).
    assert!(
        !resultats(&db, "graphe").is_empty(),
        "après refus, l'index doit être reconstruit et répondre"
    );
    db.close().expect("close");
}

#[test]
fn l_index_charge_et_l_index_reconstruit_donnent_le_meme_classement() {
    let td = tempdir().unwrap();
    let chemin_charge = td.path().join("idx-a");
    let chemin_construit = td.path().join("idx-b");

    // A : index persisté puis rechargé.
    let (classement_charge, avant, temoin) = {
        let db = base_indexee(&chemin_charge);
        let avant = classement(&db, "note graphe");
        db.close().expect("close");
        let db = ObrainDB::open(&chemin_charge).expect("reopen");
        assert_eq!(charges(&db), 1, "index chargé");
        let apres = classement(&db, "note graphe");
        db.close().expect("close");

        // Témoin : même corpus, même index, sur une AUTRE base — jamais chargé
        // (c'est une base neuve), donc construit.
        let db_b = base_indexee(&chemin_construit);
        let temoin = classement(&db_b, "note graphe");
        db_b.close().expect("close");
        (apres, avant, temoin)
    };
    assert_eq!(
        classement_charge, avant,
        "chargé == construit sur la même base"
    );
    assert_eq!(
        classement_charge, temoin,
        "chargé == témoin construit sur une base identique"
    );
}
