//! ── L'OUVERTURE EN LECTURE SEULE NE BALAIE PLUS LA BASE, ET VOIT TOUJOURS
//!    UNE BASE INCOHÉRENTE ──────────────────────────────────────────────────
//!
//! Trois vérifications faisaient de l'ouverture un coût en O(N) (~8 ms par
//! million de nœuds) : le recomptage des compteurs d'instantané contre les
//! zones (décision du 2026-09-15), le relevé des filigranes (balayage arrière
//! depuis la capacité préallouée) et le CRC de la colonne de degrés. En lecture
//! seule, elles sont désormais différées ou bornées. Chaque test ci-dessous
//! CORROMPT l'élément qu'une vérification protège et montre que l'incohérence
//! est toujours vue — au premier lecteur au lieu de l'ouverture.

use obrain_common::types::NodeId;
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{DictSnapshot, SubstrateStore};
use std::path::Path;

const N: usize = 300;

/// Base propre : `N` personnes, une arête `CONNAIT` vers la précédente, un
/// label `Ancien` sur un nœud sur trois.
fn base(chemin: &Path) {
    let s = SubstrateStore::create(chemin).expect("création");
    let mut prec: Option<NodeId> = None;
    for i in 0..N {
        let id = if i % 3 == 0 {
            s.create_node(&["Personne", "Ancien"])
        } else {
            s.create_node(&["Personne"])
        };
        if let Some(p) = prec {
            s.create_edge(id, p, "CONNAIT");
        }
        prec = Some(id);
    }
    s.flush().expect("flush");
    s.close().expect("close");
}

fn reecrire_dict(chemin: &Path, f: impl FnOnce(&mut DictSnapshot)) {
    let p = chemin.join("substrate.dict");
    let mut d = DictSnapshot::load(&p).expect("dict");
    f(&mut d);
    d.persist(&p).expect("réécrire le dict");
}

#[test]
fn ouvrir_une_base_propre_ne_lance_aucune_verification_pleine() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("propre");
    base(&chemin);

    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(
        s.nb_verifications_pleines(),
        0,
        "l'ouverture en lecture seule a balayé les zones pour vérifier les compteurs"
    );
    assert_eq!(s.node_count(), N);
    assert_eq!(
        s.nb_verifications_pleines(),
        1,
        "la vérification est due au premier lecteur des compteurs, une fois"
    );
    assert_eq!(s.edge_count(), N - 1);
    assert_eq!(
        s.nb_verifications_pleines(),
        1,
        "une seule fois par session"
    );
}

/// Les compteurs persistés MENTENT (la dérive « IN_MISSION 4660 pour 2347 »
/// qui a motivé la décision du 2026-09-15) : aucun compte faux n'est servi.
#[test]
fn des_compteurs_persistes_faux_ne_sont_jamais_servis() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("compteurs-faux");
    base(&chemin);
    reecrire_dict(&chemin, |d| {
        let c = d.counters.as_mut().expect("compteurs persistés");
        c.total_live_nodes = 4660;
        c.total_live_edges = 4660;
        for v in c.label_counts.iter_mut() {
            if *v > 0 {
                *v *= 2;
            }
        }
        for (_, v) in c.edge_type_counts.iter_mut() {
            *v += 1000;
        }
    });

    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(
        s.nb_verifications_pleines(),
        0,
        "rien n'est balayé à l'ouverture"
    );
    assert_eq!(s.node_count(), N, "total des nœuds");
    assert_eq!(s.edge_count(), N - 1, "total des arêtes");
    assert_eq!(s.node_count_by_label("Personne"), N, "compte par label");
    assert_eq!(
        s.node_count_by_label("Ancien"),
        N.div_ceil(3),
        "compte par label"
    );
    assert_eq!(
        s.live_count_by_edge_type("CONNAIT"),
        (N - 1) as u64,
        "compte par type d'arête"
    );
}

/// Chaque lecteur, pris SEUL en premier, déclenche la vérification : aucun
/// n'est une porte dérobée vers les compteurs non vérifiés.
#[test]
fn chaque_lecteur_de_compteurs_declenche_la_verification() {
    type Lecteur = fn(&SubstrateStore) -> u64;
    let lecteurs: [(&str, Lecteur); 4] = [
        ("node_count", |s| s.node_count() as u64),
        ("edge_count", |s| s.edge_count() as u64),
        ("node_count_by_label", |s| {
            s.node_count_by_label("Personne") as u64
        }),
        ("live_count_by_edge_type", |s| {
            s.live_count_by_edge_type("CONNAIT")
        }),
    ];
    let attendus = [N as u64, (N - 1) as u64, N as u64, (N - 1) as u64];
    for ((nom, lire), attendu) in lecteurs.into_iter().zip(attendus) {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("lecteur");
        base(&chemin);
        reecrire_dict(&chemin, |d| {
            let c = d.counters.as_mut().unwrap();
            c.total_live_nodes = 1;
            c.total_live_edges = 1;
            c.label_counts = [1; 64];
            for (_, v) in c.edge_type_counts.iter_mut() {
                *v = 1;
            }
        });
        let s = SubstrateStore::open_read_only(&chemin).unwrap();
        assert_eq!(lire(&s), attendu, "{nom} servi sans vérification");
    }
}

/// La borne d'allocation ET le dictionnaire sont en retard sur les zones (une
/// borne restaurée d'ailleurs, un fichier tronqué) : la sonde voit des
/// enregistrements vivants au-delà, et le relevé complet reprend.
#[test]
fn une_borne_d_allocation_en_retard_est_vue_et_les_noeuds_restent_visibles() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("borne-en-retard");
    base(&chemin);
    reecrire_dict(&chemin, |d| {
        d.next_node_id = 10;
        d.next_edge_id = 10;
    });
    // Même disposition que `BorneAllocation` : magie, nœud, arête (u64 natifs).
    let alloc = chemin.join("substrate.alloc");
    let mut octets = std::fs::read(&alloc).expect("substrate.alloc présent");
    octets[8..16].copy_from_slice(&10u64.to_ne_bytes());
    octets[16..24].copy_from_slice(&10u64.to_ne_bytes());
    std::fs::write(&alloc, &octets).unwrap();

    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(
        s.node_ids().len(),
        N,
        "des nœuds vivants au-delà de la borne sont devenus invisibles"
    );
    assert_eq!(s.node_count(), N);
    assert_eq!(s.edge_count(), N - 1);
}

/// La colonne de degrés a un CRC faux : elle n'est plus contrôlée à
/// l'ouverture, mais au premier degré lu — et les degrés restent exacts.
#[test]
fn une_colonne_de_degres_corrompue_est_vue_au_premier_degre_lu() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("degres");
    base(&chemin);
    let colonne = chemin.join("substrate.degrees.node.u32");
    let mut octets = std::fs::read(&colonne).unwrap();
    // Contenu ET CRC faux : un payload remis à zéro sous son en-tête d'origine.
    for b in octets.iter_mut().skip(64) {
        *b = 0;
    }
    std::fs::write(&colonne, &octets).unwrap();

    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    let ids = s.node_ids();
    let sortants: usize = ids.iter().map(|&id| s.out_degree(id) as usize).sum();
    let entrants: usize = ids.iter().map(|&id| s.in_degree(id) as usize).sum();
    assert_eq!(
        sortants,
        N - 1,
        "degrés sortants exacts malgré la colonne corrompue"
    );
    assert_eq!(
        entrants,
        N - 1,
        "degrés entrants exacts malgré la colonne corrompue"
    );
}

/// Base de `n` nœuds en chaîne (`CONNAIT` vers le PRÉCÉDENT), pour les tests de
/// troncature : assez grande pour que la troncature dépasse la tolérance.
fn base_de(chemin: &Path, n: usize) {
    let s = SubstrateStore::create(chemin).expect("création");
    let mut prec: Option<NodeId> = None;
    for _ in 0..n {
        let id = s.create_node(&["Personne"]);
        if let Some(p) = prec {
            s.create_edge(id, p, "CONNAIT");
        }
        prec = Some(id);
    }
    s.flush().expect("flush");
    s.close().expect("close");
}

fn lister(chemin: &Path) -> Vec<(String, u64)> {
    let mut v: Vec<_> = std::fs::read_dir(chemin)
        .unwrap()
        .map(|e| {
            let e = e.unwrap();
            (
                e.file_name().to_string_lossy().into_owned(),
                e.metadata().unwrap().len(),
            )
        })
        .collect();
    v.sort();
    v
}

/// DÉFAUT RELEVÉ À LA RELECTURE DE #118 : `substrate.nodes` réduit à 60 000
/// octets, la lecture seule rendait 1 499 nœuds sur 2 000 — sans erreur ni
/// avertissement. Elle refuse désormais, par une erreur nommée, sans rien écrire.
#[test]
fn une_zone_de_noeuds_tronquee_fait_echouer_l_ouverture_par_une_erreur_nommee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("tronquee-noeuds");
    base_de(&chemin, 2000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(chemin.join("substrate.nodes"))
        .unwrap()
        .set_len(60_000)
        .unwrap();
    let avant = lister(&chemin);

    let erreur = match SubstrateStore::open_read_only(&chemin) {
        Ok(s) => panic!(
            "ouverture acceptée : {} nœuds rendus sur 2000, sans erreur",
            s.node_count()
        ),
        Err(e) => e.to_string(),
    };
    assert!(
        erreur.contains("substrate.nodes") && erreur.contains("tronqué"),
        "refus non nommé : {erreur}"
    );
    assert_eq!(lister(&chemin), avant, "le refus a modifié le dossier");
}

#[test]
fn une_zone_d_aretes_tronquee_fait_echouer_l_ouverture_par_une_erreur_nommee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("tronquee-aretes");
    base_de(&chemin, 2000);
    std::fs::OpenOptions::new()
        .write(true)
        .open(chemin.join("substrate.edges"))
        .unwrap()
        .set_len(3_600)
        .unwrap();
    let avant = lister(&chemin);

    let erreur = match SubstrateStore::open_read_only(&chemin) {
        Ok(_) => panic!("ouverture acceptée sur une zone d'arêtes tronquée"),
        Err(e) => e.to_string(),
    };
    assert!(
        erreur.contains("substrate.edges") && erreur.contains("tronqué"),
        "refus non nommé : {erreur}"
    );
    assert_eq!(lister(&chemin), avant, "le refus a modifié le dossier");
}

/// Une zone absente alors que le dictionnaire annonce des nœuds : même refus.
#[test]
fn une_zone_de_noeuds_absente_fait_echouer_l_ouverture() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("sans-noeuds");
    base_de(&chemin, 2000);
    std::fs::remove_file(chemin.join("substrate.nodes")).unwrap();
    assert!(
        SubstrateStore::open_read_only(&chemin).is_err(),
        "ouverture acceptée sans zone de nœuds"
    );
}

/// Une base saine, de la taille des tests de troncature, s'ouvre : la garde ne
/// refuse pas une base légitime.
#[test]
fn une_base_saine_de_2000_noeuds_n_est_pas_dite_tronquee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("saine");
    base_de(&chemin, 2000);
    let s = SubstrateStore::open_read_only(&chemin).expect("base saine refusée");
    assert_eq!(s.node_count(), 2000);
}

/// (g) `out_degree(NodeId(1)) == 0` n'est pas une régression : les arêtes de la
/// fabrication pointent du nœud vers le PRÉCÉDENT, donc le premier nœud n'a aucune
/// arête sortante et une arête entrante.
#[test]
fn les_degres_de_la_chaine_sont_ceux_de_la_fabrication() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("chaine");
    base_de(&chemin, 50);
    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    let ids = s.node_ids();
    let (premier, second, dernier) = (ids[0], ids[1], ids[ids.len() - 1]);
    assert_eq!(
        s.out_degree(premier),
        0,
        "le premier nœud n'a pas d'arête sortante"
    );
    assert_eq!(
        s.in_degree(premier),
        1,
        "…et une arête entrante (du second)"
    );
    assert_eq!(s.out_degree(second), 1);
    assert_eq!(s.out_degree(dernier), 1);
    assert_eq!(s.in_degree(dernier), 0);
}

// ── UNE BASE SAINE DONT UNE ZONE VA GRANDIR ───────────────────────────────
//
// Un écrivain réserve ses emplacements par blocs et le dictionnaire enregistre
// la borne RÉSERVÉE, en avance d'un bloc au plus sur le dernier emplacement
// écrit. Quand la zone est sur le point de grandir, son fichier ne couvre pas
// encore la fin du bloc. La garde de troncature tolérait moins qu'un bloc :
// elle refusait alors une base saine, en la disant tronquée.

/// Ce que le dictionnaire annonce et ce que le fichier de zone contient, en
/// emplacements.
fn annonces_et_contenus(chemin: &Path, zone: &str, taille_record: usize) -> (u64, u64) {
    let d = DictSnapshot::load(&chemin.join("substrate.dict")).expect("dict");
    let annonces = if zone == "substrate.nodes" {
        d.next_node_id
    } else {
        d.next_edge_id
    };
    let octets = std::fs::metadata(chemin.join(zone)).expect("zone").len();
    (annonces, octets / taille_record as u64)
}

/// Fait grandir la base jusqu'à ce que le dictionnaire annonce au moins
/// `avance` emplacements de plus que `zone` n'en contient, puis rend le nombre
/// d'entités créées. Aucune taille de fichier n'est supposée : la fenêtre est
/// cherchée, elle se trouve avant chaque croissance de la zone.
fn grandir_jusqu_a_la_fenetre(
    s: &SubstrateStore,
    chemin: &Path,
    zone: &str,
    taille_record: usize,
    avance: u64,
    mut creer: impl FnMut(&SubstrateStore),
) -> u64 {
    let mut crees = 0u64;
    loop {
        s.flush().expect("flush");
        let (annonces, contenus) = annonces_et_contenus(chemin, zone, taille_record);
        if annonces >= contenus + avance {
            return crees;
        }
        assert!(
            crees < 400_000,
            "aucune fenêtre trouvée avant 400 000 entités"
        );
        // Loin de la fin du fichier, on avance d'un coup ; près d'elle, pas à pas.
        let libres = contenus.saturating_sub(annonces);
        let pas = if libres > 1_024 { libres - 1_024 } else { 32 };
        for _ in 0..pas {
            creer(s);
        }
        crees += pas;
    }
}

#[test]
fn une_base_saine_dont_la_zone_des_noeuds_va_grandir_s_ouvre() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("noeuds-avant-croissance");
    let s = SubstrateStore::create(&chemin).expect("création");
    let taille = obrain_substrate::record::NodeRecord::SIZE;
    // 65 emplacements d'avance : un de plus que l'ancienne tolérance.
    let n = grandir_jusqu_a_la_fenetre(&s, &chemin, "substrate.nodes", taille, 65, |s| {
        s.create_node(&["Personne"]);
    });
    s.close().expect("close");
    let (annonces, contenus) = annonces_et_contenus(&chemin, "substrate.nodes", taille);
    assert!(
        annonces >= contenus + 65,
        "la fermeture a refermé la fenêtre : {annonces} annoncés, {contenus} contenus"
    );
    let avant = lister(&chemin);

    let lecteur = SubstrateStore::open_read_only(&chemin)
        .unwrap_or_else(|e| panic!("base saine de {n} nœuds refusée : {e}"));
    assert_eq!(lecteur.node_count() as u64, n);
    drop(lecteur);
    assert_eq!(lister(&chemin), avant, "l'ouverture a modifié le dossier");
}

#[test]
fn une_base_saine_dont_la_zone_des_aretes_va_grandir_s_ouvre() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("aretes-avant-croissance");
    let s = SubstrateStore::create(&chemin).expect("création");
    let (a, b) = (s.create_node(&["Personne"]), s.create_node(&["Personne"]));
    let taille = obrain_substrate::record::EdgeRecord::SIZE;
    let n = grandir_jusqu_a_la_fenetre(&s, &chemin, "substrate.edges", taille, 65, |s| {
        s.create_edge(a, b, "CONNAIT");
    });
    s.close().expect("close");
    let (annonces, contenus) = annonces_et_contenus(&chemin, "substrate.edges", taille);
    assert!(
        annonces >= contenus + 65,
        "la fermeture a refermé la fenêtre : {annonces} annoncés, {contenus} contenus"
    );

    let lecteur = SubstrateStore::open_read_only(&chemin)
        .unwrap_or_else(|e| panic!("base saine de {n} arêtes refusée : {e}"));
    assert_eq!(lecteur.edge_count() as u64, n);
}

/// La garde voit toujours un fichier ramené à plus d'un bloc sous la borne
/// annoncée : ici 300 emplacements sous elle, dont des nœuds écrits.
#[test]
fn une_troncature_d_un_peu_plus_d_un_bloc_est_toujours_refusee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("tronquee-d-un-bloc");
    base_de(&chemin, 60_000);
    let taille = obrain_substrate::record::NodeRecord::SIZE as u64;
    let (annonces, _) = annonces_et_contenus(&chemin, "substrate.nodes", taille as usize);
    std::fs::OpenOptions::new()
        .write(true)
        .open(chemin.join("substrate.nodes"))
        .unwrap()
        .set_len((annonces - 300) * taille)
        .unwrap();
    let erreur = match SubstrateStore::open_read_only(&chemin) {
        Ok(s) => panic!("ouverture acceptée : {} nœuds rendus", s.node_count()),
        Err(e) => e.to_string(),
    };
    assert!(
        erreur.contains("substrate.nodes") && erreur.contains("tronqué"),
        "refus non nommé : {erreur}"
    );
}

/// Copie `base` dans un dossier neuf, puis ramène `substrate.nodes` à `emplacements`.
fn copie_tronquee(base: &Path, emplacements: u64) -> tempfile::TempDir {
    let td = tempfile::tempdir().unwrap();
    for entree in std::fs::read_dir(base).unwrap() {
        let entree = entree.unwrap();
        if entree.file_type().unwrap().is_file() {
            std::fs::copy(entree.path(), td.path().join(entree.file_name())).unwrap();
        }
    }
    let taille = obrain_substrate::record::NodeRecord::SIZE as u64;
    std::fs::OpenOptions::new()
        .write(true)
        .open(td.path().join("substrate.nodes"))
        .unwrap()
        .set_len(emplacements * taille)
        .unwrap();
    td
}

/// #605. La copie a le droit de perdre la réserve, pas un seul octet
/// du dernier enregistrement écrit.
#[test]
fn une_copie_incomplete_a_moins_d_un_bloc_de_la_borne_est_refusee() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("complete");
    base_de(&chemin, 60_000);
    let taille = obrain_substrate::record::NodeRecord::SIZE;
    let (annonces, _) = annonces_et_contenus(&chemin, "substrate.nodes", taille);
    // 60 000 nœuds écrits aux emplacements 1 à 60 000 ; la borne réservée est au-delà.
    assert!(
        annonces > 60_001 && annonces <= 60_001 + 256,
        "borne {annonces}"
    );
    let ecrits = 60_001u64;

    // Un emplacement de plus qu'un bloc sous la borne : refusée.
    let copie = copie_tronquee(&chemin, annonces - 257);
    assert!(SubstrateStore::open_read_only(copie.path()).is_err());

    // Coupée au-delà du dernier nœud écrit : rien n'est perdu, et rien n'est refusé.
    // L'ancienne tolérance (64) refusait cette copie dès qu'il lui manquait 65 emplacements
    // réservés, écrits ou non.
    let copie = copie_tronquee(&chemin, ecrits);
    let lecteur = SubstrateStore::open_read_only(copie.path()).expect("copie complète");
    assert_eq!(lecteur.node_count(), 60_000);
    let presents = lecteur.node_ids();
    assert_eq!(presents, (1..ecrits).map(NodeId).collect::<Vec<_>>());
    let dernier = NodeId(ecrits - 1);
    assert_eq!(lecteur.node_has_label(dernier, "Personne"), Some(true));
    assert_eq!(lecteur.out_degree(dernier), 1);
    drop(lecteur);

    for garde in [annonces - 256, ecrits - 40, ecrits - 1] {
        assert!(garde < ecrits);
        let copie = copie_tronquee(&chemin, garde);
        let avant = lister(copie.path());
        let erreur = match SubstrateStore::open_read_only(copie.path()) {
            Ok(s) => panic!(
                "copie amputée acceptée avec {} nœuds sur 60 000",
                s.node_count()
            ),
            Err(e) => e.to_string(),
        };
        assert!(
            erreur.contains("substrate.nodes") && erreur.contains("tronqué"),
            "{erreur}"
        );
        assert_eq!(lister(copie.path()), avant);
    }
}

#[test]
fn le_dernier_slot_supprime_garde_son_etendue_meme_a_un_octet_pres() {
    use obrain_substrate::record::{EdgeRecord, NodeRecord};

    for (nom, taille, slots) in [
        ("substrate.nodes", NodeRecord::SIZE, 4),
        ("substrate.edges", EdgeRecord::SIZE, 3),
    ] {
        let td = tempfile::tempdir().unwrap();
        let chemin = td.path().join("kb");
        {
            let s = SubstrateStore::create(&chemin).unwrap();
            let a = s.create_node(&["A"]);
            let b = s.create_node(&["B"]);
            let c = s.create_node(&["C"]);
            s.create_edge(a, b, "R");
            let derniere = s.create_edge(b, c, "R");
            assert!(s.delete_edge(derniere));
            assert!(s.delete_node(c));
            s.close().unwrap();
        }
        let zone = std::fs::OpenOptions::new()
            .write(true)
            .open(chemin.join(nom))
            .unwrap();
        let octets = (slots * taille) as u64;
        zone.set_len(octets).unwrap();
        {
            let s = SubstrateStore::open_read_only(&chemin).unwrap();
            let e = s.etendues_verifiees_a_ouverture().unwrap();
            assert_eq!((e.noeuds, e.aretes), (4, 3));
            assert_eq!((s.node_count(), s.edge_count()), (2, 1));
        }
        zone.set_len(octets - 1).unwrap();
        let Err(erreur) = SubstrateStore::open_read_only(&chemin) else {
            panic!("dernier enregistrement incomplet accepté : {nom}");
        };
        assert!(erreur.to_string().contains(nom));
    }
}

#[test]
fn le_recu_suit_le_checkpoint_et_la_reouverture_exclusive() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base(&chemin);
    let lire = || {
        SubstrateStore::open_read_only(&chemin)
            .unwrap()
            .etendues_verifiees_a_ouverture()
            .expect("reçu de la génération courante")
    };
    let initial = lire();
    assert_eq!((initial.noeuds, initial.aretes), (N as u64 + 1, N as u64));
    let dernier = {
        let s = SubstrateStore::open(&chemin).unwrap();
        let id = s.create_node(&["Nouveau"]);
        s.checkpoint().unwrap();
        id
    };
    let apres = lire();
    assert!(apres.ancre_wal > initial.ancre_wal);
    assert_eq!(
        (apres.noeuds, apres.aretes),
        (dernier.0 + 1, initial.aretes)
    );
    let copie = copie_tronquee(&chemin, dernier.0);
    assert!(SubstrateStore::open_read_only(copie.path()).is_err());
    // Un écrivain ne doit pas entériner la troncature par un checkpoint.
    let Err(erreur) = SubstrateStore::open(copie.path()) else {
        panic!("copie amputée acceptée en écriture");
    };
    assert!(erreur.to_string().contains("substrate.nodes"));
    assert!(SubstrateStore::open_read_only(copie.path()).is_err());
}

#[test]
fn ni_une_ancienne_base_ni_une_ancre_discordante_ne_sont_dites_verifiees() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base(&chemin);
    let non_verifie = || {
        let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
        assert_eq!(lecteur.etendues_verifiees_a_ouverture(), None);
        assert_eq!(lecteur.node_count(), N);
    };
    let recu = DictSnapshot::load(&chemin.join("substrate.dict"))
        .unwrap()
        .etendues
        .unwrap();
    reecrire_dict(&chemin, |d| d.etendues.as_mut().unwrap().fin_wal += 8192);
    non_verifie();
    reecrire_dict(&chemin, |d| {
        d.etendues = Some(recu);
        d.etendues.as_mut().unwrap().ancre_wal += 1;
    });
    non_verifie();
    reecrire_dict(&chemin, |d| d.etendues = None);
    non_verifie();
    SubstrateStore::open(&chemin).unwrap().close().unwrap();
    non_verifie();
    let d = DictSnapshot::load(&chemin.join("substrate.dict")).unwrap();
    assert!(d.etendues.is_none());
}

#[test]
fn un_ecrivain_partage_ne_certifie_pas_les_ecritures_des_pairs() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base(&chemin);
    let dict = || DictSnapshot::load(&chemin.join("substrate.dict")).unwrap();
    let avant = dict().etendues.unwrap();
    {
        let s = SubstrateStore::open_shared_write(&chemin).unwrap();
        s.create_node(&["Personne"]);
        s.close().unwrap();
    }
    assert_eq!(dict().etendues, Some(avant));
    let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(lecteur.etendues_verifiees_a_ouverture(), None);
    assert_eq!(lecteur.node_count(), N + 1);
}

#[test]
fn un_echec_de_publication_ne_valide_pas_le_recu_precedent() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let s = SubstrateStore::create(&chemin).unwrap();
    s.create_node(&["N"]);
    s.flush().unwrap();
    let dict = chemin.join("substrate.dict");
    let ancien = td.path().join("ancien");
    let avant = DictSnapshot::load(&dict).unwrap().etendues.unwrap();
    s.create_node(&["N"]);
    // Bloquer la publication après le msync puis restaurer le dernier
    // dictionnaire publié, comme après une panne avant le rename.
    std::fs::rename(&dict, &ancien).unwrap();
    std::fs::create_dir(&dict).unwrap();
    assert!(s.flush().is_err());
    drop(s);
    std::fs::remove_dir(&dict).unwrap();
    std::fs::rename(&ancien, &dict).unwrap();
    assert_eq!(DictSnapshot::load(&dict).unwrap().etendues, Some(avant));
    let lecteur = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(lecteur.etendues_verifiees_a_ouverture(), None);
}

#[test]
fn le_flush_ne_certifie_pas_une_transaction_en_vol() {
    use obrain_common::types::{EpochId, TransactionId};
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    let s = SubstrateStore::create(&chemin).unwrap();
    let lire = || {
        DictSnapshot::load(&chemin.join("substrate.dict"))
            .unwrap()
            .etendues
            .unwrap()
    };
    s.create_node(&["N"]);
    s.flush().unwrap();
    let avant = lire();
    s.create_node_versioned(&["N"], EpochId::new(1), TransactionId::new(123));
    s.flush().unwrap();
    assert_eq!(lire(), avant);
}

#[test]
fn les_ecritures_en_groupe_sont_mesurees_apres_vidage_du_tampon() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    {
        let s = SubstrateStore::create(&chemin).unwrap();
        s.writer().activer_group_commit_wal();
        s.create_node(&["N"]);
        s.close().unwrap();
    }
    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    let recu = s.etendues_verifiees_a_ouverture().unwrap();
    assert_eq!((recu.noeuds, recu.aretes), (2, 0));
}

#[test]
fn une_base_v7_conserve_la_tolerance_du_bloc_sans_promettre_la_longueur() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    base(&chemin);
    reecrire_dict(&chemin, |d| d.etendues = None);
    let copie = copie_tronquee(&chemin, N as u64 + 1);
    let s = SubstrateStore::open_read_only(copie.path()).unwrap();
    assert_eq!(s.etendues_verifiees_a_ouverture(), None);
    assert_eq!(s.node_count(), N);
    let trop_courte = copie_tronquee(&chemin, 100);
    assert!(SubstrateStore::open_read_only(trop_courte.path()).is_err());
}

#[test]
fn trop_de_marqueurs_ne_declenchent_pas_un_controle_illimite_du_journal() {
    let td = tempfile::tempdir().unwrap();
    let chemin = td.path().join("kb");
    {
        let s = SubstrateStore::create(&chemin).unwrap();
        s.create_node(&["N"]);
        s.flush().unwrap();
        let fin = s.writer().wal().offset();
        for _ in 0..150 {
            s.writer().commit().unwrap();
        }
        assert!(s.writer().wal().offset() > fin + 4096);
    }
    let s = SubstrateStore::open_read_only(&chemin).unwrap();
    assert_eq!(s.etendues_verifiees_a_ouverture(), None);
    assert_eq!(s.node_count(), 1);
    drop(s);
    // Le statut non vérifié n'efface pas le minimum déjà écrit.
    let copie = copie_tronquee(&chemin, 1);
    assert!(SubstrateStore::open_read_only(copie.path()).is_err());
}
