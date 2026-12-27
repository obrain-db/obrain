//! Deux ouvertures d'une même base publient les mêmes fichiers (obrain#709) : dans un processus
//! ou dans deux, aucune ne doit emporter ni tronquer ce que l'autre écrit.

use std::path::Path;
use std::process::Command;
use std::sync::Barrier;

use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};
use obrain_substrate::{DeclarationIndex, DeclarationProcedure, SubstrateStore};

const DOSSIER: &str = "OBRAIN_TEST_PUBLICATIONS";
const FILS: usize = 4;
const TOURS: usize = 12;

fn declaration(qui: &str, n: usize) -> DeclarationIndex {
    DeclarationIndex {
        genre: "text".into(),
        label: qui.into(),
        propriete: format!("p{n}"),
        dimension: None,
        metrique: None,
    }
}

fn procedure(qui: &str, n: usize) -> DeclarationProcedure {
    DeclarationProcedure {
        name: format!("{qui}.p{n}"),
        params: vec![],
        returns: vec![],
        body: "RETURN 1".into(),
    }
}

fn declarer(s: &SubstrateStore, qui: &str) {
    for n in 0..TOURS {
        s.declarer_index(declaration(qui, n)).unwrap();
        s.nommer_index("text", qui, &format!("p{n}"), &format!("{qui}_{n}"))
            .unwrap();
        s.declarer_procedure(procedure(qui, n)).unwrap();
        s.declarer_type("node", &format!("{qui}{n}"), "{}").unwrap();
    }
}

fn verifier(chemin: &Path, attendues: usize) {
    let s = SubstrateStore::open(chemin).unwrap();
    assert_eq!(s.declarations_index().len(), attendues, "index");
    assert_eq!(s.noms_index().len(), attendues, "noms d'index");
    assert_eq!(s.declarations_procedure().len(), attendues, "procédures");
    assert_eq!(s.declarations_type().len(), attendues, "types");
}

#[test]
fn aucune_declaration_ne_se_perd_entre_fils() {
    let td = tempfile::tempdir().unwrap();
    drop(SubstrateStore::create(td.path()).unwrap());
    let depart = Barrier::new(FILS);
    std::thread::scope(|fils| {
        for fil in 0..FILS {
            let depart = &depart;
            let chemin = td.path();
            fils.spawn(move || {
                let s = SubstrateStore::open_shared_write(chemin).unwrap();
                depart.wait();
                declarer(&s, &format!("Fil{fil}"));
            });
        }
    });
    verifier(td.path(), FILS * TOURS);
}

#[test]
fn aucune_declaration_ne_se_perd_entre_processus() {
    if let Ok(chemin) = std::env::var(DOSSIER) {
        let s = SubstrateStore::open_shared_write(chemin).unwrap();
        declarer(&s, &format!("Processus{}", std::process::id()));
        return;
    }
    let td = tempfile::tempdir().unwrap();
    drop(SubstrateStore::create(td.path()).unwrap());
    let enfants: Vec<_> = (0..FILS)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "aucune_declaration_ne_se_perd_entre_processus"])
                .env(DOSSIER, td.path())
                .spawn()
                .unwrap()
        })
        .collect();
    for mut enfant in enfants {
        assert!(enfant.wait().unwrap().success());
    }
    verifier(td.path(), FILS * TOURS);
}

/// Chaque checkpoint réécrit les index de propriétés que les autres ouvertures projettent. Une
/// seule qui tronquerait le fichier d'une autre tuerait ce processus.
#[test]
fn les_index_se_fusionnent_a_plusieurs() {
    let td = tempfile::tempdir().unwrap();
    let s = SubstrateStore::create(td.path()).unwrap();
    let noeuds: Vec<_> = (0..FILS).map(|_| s.create_node(&["N"])).collect();
    drop(s);
    let depart = Barrier::new(FILS);
    std::thread::scope(|fils| {
        for (fil, noeud) in noeuds.iter().enumerate() {
            let depart = &depart;
            let chemin = td.path();
            fils.spawn(move || {
                let s = SubstrateStore::open_shared_write(chemin).unwrap();
                depart.wait();
                for tour in 0..60 {
                    s.set_node_property(*noeud, &format!("cle{fil}"), (tour as i64).into());
                    s.fusionner_index_ordonne().unwrap();
                    s.fusionner_index_egalite().unwrap();
                    s.fusionner_index_ord_valeur().unwrap();
                }
            });
        }
    });
    let s = SubstrateStore::open(td.path()).unwrap();
    for (fil, noeud) in noeuds.iter().enumerate() {
        let lue = s.get_node_property(*noeud, &format!("cle{fil}").as_str().into());
        assert_eq!(lue, Some(59.into()), "fil {fil}");
    }
}

/// Un pair tronque le journal pendant qu'on le balaie : le balayage reprend, il n'échoue pas.
#[test]
fn balayer_un_journal_que_l_on_tronque() {
    let td = tempfile::tempdir().unwrap();
    let wal = td.path().join("substrate.wal");
    let fichier = std::fs::File::create(&wal).unwrap();
    let fini = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|fils| {
        fils.spawn(|| {
            while !fini.load(std::sync::atomic::Ordering::Relaxed) {
                fichier.set_len(1 << 20).unwrap();
                fichier.set_len(0).unwrap();
            }
        });
        for depuis in (0..4000).map(|i| (i % 4) * 4096) {
            let vue = obrain_substrate::wal_io::plus_ancienne_declaration_en_vol(&wal, depuis);
            if vue.is_err() {
                fini.store(true, std::sync::atomic::Ordering::Relaxed);
            }
            assert!(vue.unwrap().is_none());
        }
        fini.store(true, std::sync::atomic::Ordering::Relaxed);
    });
}
