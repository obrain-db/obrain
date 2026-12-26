//! (obrain#674) Des écrivains partagés meurent au milieu de leurs écritures, un autre continue
//! sur les mêmes pages, puis le courant est coupé. Rien de ce que le survivant a écrit ne se
//! perd, quelles que soient les pages que le disque avait gardées.
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};

use obrain_common::types::{NodeId, PropertyKey, Value};
use obrain_core::graph::{GraphStore as _, GraphStoreMut as _};

use crate::SubstrateStore;

const PAGE: usize = 4096;

/// Combien de trames de propriétés ce processus portera encore au WAL ; à la suivante il meurt,
/// sa page écrite.
static TRAMES_AVANT_DE_MOURIR: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn mourir_ici() {
    let restantes = TRAMES_AVANT_DE_MOURIR.load(Ordering::Relaxed);
    if restantes != u64::MAX && TRAMES_AVANT_DE_MOURIR.fetch_sub(1, Ordering::Relaxed) == 0 {
        std::process::abort();
    }
}

/// Le rôle de l'écrivain tué : il écrit la même clé jusqu'à en mourir.
#[test]
fn enfant() {
    let (Ok(base), Ok(trames)) = (
        std::env::var("OBRAIN_ECRIVAIN_TUE"),
        std::env::var("OBRAIN_TRAMES"),
    ) else {
        return;
    };
    let s = SubstrateStore::open_shared_write(Path::new(&base)).unwrap();
    TRAMES_AVANT_DE_MOURIR.store(trames.parse().unwrap(), Ordering::Relaxed);
    for i in 0..i64::MAX {
        // De longueurs diverses : un trou de vingt-huit zéros se lirait comme sept `NULL`.
        let valeur = if i % 2 == 0 {
            Value::Int64(i)
        } else {
            Value::Bool(i % 3 == 0)
        };
        s.set_node_property(NodeId(1), "en_cours", valeur);
    }
}

fn fichiers(base: &Path) -> BTreeMap<String, Vec<u8>> {
    (std::fs::read_dir(base).unwrap())
        .map(Result::unwrap)
        .filter(|f| f.file_type().unwrap().is_file())
        .map(|f| {
            let nom = f.file_name().into_string().unwrap();
            (nom, std::fs::read(f.path()).unwrap())
        })
        .collect()
}

#[test]
fn le_survivant_ne_perd_rien() {
    let td = tempfile::tempdir().unwrap();
    let base = td.path().join("base");
    let ecrire = |tour: usize| {
        let s = SubstrateStore::open_shared_write(&base).unwrap();
        s.set_node_property(NodeId(1), "survivant", format!("tour {tour}").into());
    };
    {
        let s = SubstrateStore::create(&base).unwrap();
        assert_eq!(s.create_node(&["N"]), NodeId(1));
        s.close().unwrap();
    }
    // Ce que le dernier checkpoint a synchronisé.
    let ancienne = fichiers(&base);
    let pair = SubstrateStore::open_shared_write(&base).unwrap();
    let mut graine = 0x5EED_0674_u64;
    let mut au_hasard = || {
        graine ^= graine << 13;
        graine ^= graine >> 7;
        graine ^= graine << 17;
        graine
    };
    for tour in 0..20 {
        let etat = Command::new(std::env::current_exe().unwrap())
            .args([
                concat!(module_path!(), "::enfant")
                    .split_once("::")
                    .unwrap()
                    .1,
                "--exact",
            ])
            .env("OBRAIN_ECRIVAIN_TUE", &base)
            .env("OBRAIN_TRAMES", (au_hasard() % 300).to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(!etat.success(), "l'enfant devait mourir");
        ecrire(tour);

        let recente = fichiers(&base);
        for coupure in 0..4 {
            let copie = td.path().join("coupee");
            let _ = std::fs::remove_dir_all(&copie);
            std::fs::create_dir(&copie).unwrap();
            for (nom, octets) in &recente {
                let mut garde = octets.clone();
                // Un `kill` seul ne perd aucune page ; le WAL, lui, est synchronisé.
                if coupure > 0 && !nom.starts_with("substrate.wal") {
                    let avant = ancienne.get(nom).map_or(&[][..], Vec::as_slice);
                    for (i, page) in garde.chunks_mut(PAGE).enumerate() {
                        if coupure == 1 || au_hasard() % 2 == 0 {
                            let vieille = avant.get(i * PAGE..).unwrap_or_default();
                            let n = vieille.len().min(page.len());
                            page.fill(0);
                            page[..n].copy_from_slice(&vieille[..n]);
                        }
                    }
                }
                std::fs::write(copie.join(nom), garde).unwrap();
            }
            let s = SubstrateStore::open(&copie).unwrap();
            let lire = |cle: &str| s.get_node_property(NodeId(1), &PropertyKey::new(cle));
            assert_eq!(
                lire("survivant"),
                Some(format!("tour {tour}").into()),
                "tour {tour}, coupure {coupure}"
            );
            let en_cours = tour == 0 || lire("en_cours").is_some();
            assert!(en_cours, "tour {tour}, coupure {coupure}");
        }
    }
    drop(pair);
}
