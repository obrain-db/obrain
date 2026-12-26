//! Une coupure de courant ne perd rien de ce qui a été validé (obrain#674).
//!
//! Un `kill -9` laisse au noyau les pages modifiées. Une coupure, elle, ne laisse que ce qui a
//! été synchronisé, plus ce que le noyau a eu le temps d'écrire, dans l'ordre qu'il a voulu. On
//! la rejoue : le WAL entier, et pour chaque page des autres fichiers, au hasard, sa version du
//! dernier checkpoint ou la dernière.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use obrain_engine::ObrainDB;

const PAGE: usize = 4096;

fn fichiers(racine: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn lister(racine: &Path, dossier: &Path, lus: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for entree in std::fs::read_dir(dossier).unwrap() {
            let chemin = entree.unwrap().path();
            if chemin.is_dir() {
                lister(racine, &chemin, lus);
            } else {
                let nom = chemin.strip_prefix(racine).unwrap().to_path_buf();
                lus.insert(nom, std::fs::read(&chemin).unwrap());
            }
        }
    }
    let mut lus = BTreeMap::new();
    lister(racine, racine, &mut lus);
    lus
}

/// Ce que le disque garde d'un fichier : `neuve` dit, page par page, si le noyau l'avait écrite.
fn page_a_page(avant: &[u8], apres: &[u8], neuve: &mut dyn FnMut() -> bool) -> Vec<u8> {
    let mut garde = vec![0u8; apres.len()];
    for (i, page) in garde.chunks_mut(PAGE).enumerate() {
        let debut = i * PAGE;
        let source = if neuve() { apres } else { avant };
        if let Some(source) = source.get(debut..) {
            let n = source.len().min(page.len());
            page[..n].copy_from_slice(&source[..n]);
        }
    }
    garde
}

/// Tout ce que la base contient.
fn photo(db: &ObrainDB) -> Vec<String> {
    let s = db.session();
    let mut lignes = Vec::new();
    for requete in [
        "MATCH (n) RETURN labels(n), properties(n)",
        "MATCH (a)-[r]->(b) RETURN a.i, type(r), properties(r), b.i",
        "MATCH ()-[r]->() RETURN count(r)",
        "MATCH ()-[r:VERS]->() RETURN count(r)",
        "MATCH (a:A {i: 7})-->(x) RETURN count(x)",
        "MATCH (a:N {i: 2007})<--(x) RETURN count(x)",
    ] {
        let rendu = s.execute(requete).expect("photo");
        lignes.extend(rendu.rows.iter().map(|l| format!("{l:?}")));
    }
    lignes.sort();
    lignes
}

fn hasard(graine: u64) -> impl FnMut() -> u64 {
    let mut etat = graine | 1;
    move || {
        etat ^= etat << 13;
        etat ^= etat >> 7;
        etat ^= etat << 17;
        etat
    }
}

struct Scene {
    checkpoint: BTreeMap<PathBuf, Vec<u8>>,
    fin: BTreeMap<PathBuf, Vec<u8>>,
    attendu: Vec<String>,
    dossier: tempfile::TempDir,
}

/// Une base checkpointée, puis des écritures validées une à une : courtes et longues, neuves et
/// réécrites, retirées, sur des nœuds et des relations d'avant et d'après.
fn scene() -> Scene {
    scene_dont(false)
}

/// `sans_bit` : les 64 étiquettes qui ont un bit sont prises, celles de la scène n'en ont pas
/// (obrain#594).
fn scene_dont(sans_bit: bool) -> Scene {
    let dossier = tempfile::tempdir().unwrap();
    let vivante = dossier.path().join("vivante");
    let db = ObrainDB::open(&vivante).unwrap();
    let s = db.session();
    let jouer = |requete: String| {
        s.execute(&requete)
            .unwrap_or_else(|e| panic!("{requete} : {e}"));
    };
    if sans_bit {
        let bits: Vec<String> = (0..64).map(|i| format!("Bit{i}")).collect();
        jouer(format!("INSERT (:{})", bits.join(":")));
    }
    for i in 0..40 {
        jouer(format!(
            "INSERT (:A {{i: {i}, t: 'avant {i}', liste: [{i}, 2], v: 1}})-[:R {{w: {i}}}]->(:B {{i: {}}})",
            i + 1000
        ));
    }
    jouer("INSERT (:Moyeu {i: 5000, emb: [0.0, 1.0]})".into());
    for i in 0..12 {
        jouer(format!(
            "MATCH (m:Moyeu) INSERT (m)-[:RAYON {{q: {i}}}]->(:J {{i: {}}})",
            i + 5001
        ));
    }
    db.wal_checkpoint().unwrap();
    let checkpoint = fichiers(&vivante);
    for i in 0..60 {
        let long = "long".repeat(200);
        jouer(format!(
            "INSERT (:N {{i: {}, t: 'court {i}', l: '{long}{i}', f: {i}.5}})",
            i + 2000
        ));
        jouer(format!(
            "MATCH (a:A {{i: {}}}) SET a.v = {i}, a.neuf{} = 'n{i}'",
            i % 40,
            i % 3
        ));
    }
    jouer("MATCH ()-[r:R]->() WHERE r.w < 10 SET r.w = r.w + 100, r.mot = 'un mot'".into());
    jouer("MATCH (a:A) WHERE a.i < 5 REMOVE a.t".into());
    jouer("MATCH (a:A) WHERE a.i > 35 DETACH DELETE a".into());
    jouer("MATCH (a:A {i: 7}), (n:N {i: 2007}) INSERT (a)-[:VERS {q: 7}]->(n)".into());
    jouer("MATCH (b:B) WHERE b.i > 1030 SET b:Marque".into());
    // Au milieu d'une chaîne de relations, en tête, et d'autres par-dessus.
    jouer("MATCH (:Moyeu)-[r:RAYON]->() WHERE r.q IN [0, 4, 5, 11] DELETE r".into());
    for i in 12..20 {
        jouer(format!(
            "MATCH (m:Moyeu) INSERT (m)-[:RAYON {{q: {i}}}]->(:J {{i: {}}})",
            i + 5001
        ));
    }
    jouer("MATCH (:Moyeu)-[r:RAYON]->() WHERE r.q = 15 DELETE r".into());
    jouer("MATCH (j:J {i: 5003}), (m:Moyeu) INSERT (j)-[:RETOUR]->(m)".into());
    // Une transaction de plusieurs instructions, et une autre annulée.
    s.execute("START TRANSACTION").unwrap();
    jouer("INSERT (:T {i: 6000, t: 'dans la transaction'})".into());
    jouer("MATCH (a:A {i: 9}) SET a.v = 900, a.dernier = 'neuf'".into());
    s.execute("COMMIT").unwrap();
    s.execute("START TRANSACTION").unwrap();
    jouer("MATCH (a:A {i: 9}) SET a.v = 901, a.annulee = true".into());
    jouer("INSERT (:Annule {i: 6001})".into());
    s.execute("ROLLBACK").unwrap();
    Scene {
        checkpoint,
        fin: fichiers(&vivante),
        attendu: photo(&db),
        dossier,
    }
}

impl Scene {
    /// Ouvre ce que laisse la coupure où `neuve` choisit les pages écrites.
    fn couper(&self, nom: &str, neuve: &mut dyn FnMut() -> bool) -> ObrainDB {
        let base = self.dossier.path().join(nom);
        for (chemin, apres) in &self.fin {
            let garde = if chemin.ends_with("substrate.wal") {
                apres.clone()
            } else {
                let avant = self.checkpoint.get(chemin).map_or(&[][..], Vec::as_slice);
                page_a_page(avant, apres, neuve)
            };
            let cible = base.join(chemin);
            std::fs::create_dir_all(cible.parent().unwrap()).unwrap();
            std::fs::write(cible, garde).unwrap();
        }
        ObrainDB::open(&base).unwrap_or_else(|e| panic!("{nom} : {e}"))
    }
}

#[track_caller]
fn pareil(nom: &str, lu: &[String], attendu: &[String]) {
    let manque: Vec<_> = attendu.iter().filter(|l| !lu.contains(l)).take(3).collect();
    let en_trop: Vec<_> = lu.iter().filter(|l| !attendu.contains(l)).take(3).collect();
    assert!(
        manque.is_empty() && en_trop.is_empty() && lu.len() == attendu.len(),
        "{nom} : {} lignes pour {}\nmanque {manque:#?}\nen trop {en_trop:#?}",
        lu.len(),
        attendu.len()
    );
}

/// Le pire et le mieux : aucune page écrite depuis le checkpoint, puis toutes.
#[test]
fn aucune_page_ou_toutes() {
    let scene = scene();
    for (nom, neuve) in [("aucune", false), ("toutes", true)] {
        let db = scene.couper(nom, &mut || neuve);
        pareil(nom, &photo(&db), &scene.attendu);
    }
}

#[test]
fn un_melange_de_pages() {
    melanger(&scene());
}

#[test]
fn un_melange_de_pages_d_etiquettes_sans_bit() {
    melanger(&scene_dont(true));
}

fn melanger(scene: &Scene) {
    for tour in 1..=60_u64 {
        let mut tirer = hasard(tour * 0x9E37_79B9);
        let nom = format!("melange {tour}");
        let part = tour % 4 + 1;
        let db = scene.couper(&nom, &mut || tirer() % 5 < part);
        pareil(&nom, &photo(&db), &scene.attendu);
    }
}

/// La base relevée s'écrit et se relit encore : une page reposée n'est pas redonnée.
#[test]
fn la_base_relevee_continue() {
    let scene = scene();
    let base = {
        let db = scene.couper("relevee", &mut || false);
        let s = db.session();
        for i in 0..40 {
            s.execute(&format!(
                "INSERT (:Suite {{i: {}, t: 'suite {i}'}})",
                i + 3000
            ))
            .unwrap();
        }
        s.execute("MATCH (n:N) SET n.f = 0.5").unwrap();
        let attendu = photo(&db);
        drop(s);
        drop(db);
        attendu
    };
    let db = ObrainDB::open(scene.dossier.path().join("relevee")).unwrap();
    pareil("rouverte", &photo(&db), &base);
    let anciennes = scene.attendu.iter().filter(|l| l.contains("avant"));
    for ligne in anciennes {
        assert!(base.contains(ligne), "perdue : {ligne}");
    }
}

/// Une coupure ou un écrivain tué laisse derrière la dernière trame entière du WAL un début de
/// trame, des zéros, ou des zéros puis d'anciennes trames. La reprise repart de la dernière : ce
/// qui est validé ensuite survit à une seconde coupure.
#[test]
fn deux_coupures_de_suite() {
    let scene = scene();
    let wal = PathBuf::from("substrate.wal");
    let entier = &scene.fin[&wal];
    let restes: [(&str, Vec<u8>); 4] = [
        ("début de trame", entier[..30].to_vec()),
        ("zéros", vec![0; 3 * PAGE]),
        ("trou", [vec![0; PAGE], entier[..5000].to_vec()].concat()),
        ("octets faux", vec![0xA5; 700]),
    ];
    for (nom, reste) in restes {
        let base = scene.dossier.path().join(format!("deux {nom}"));
        // Le disque n'a gardé des pages que leur version de `avant`.
        let couper = |avant: &BTreeMap<PathBuf, Vec<u8>>, fin: &BTreeMap<PathBuf, Vec<u8>>| {
            let _ = std::fs::remove_dir_all(&base);
            for (chemin, apres) in fin {
                let garde = match avant.get(chemin) {
                    Some(avant) if *chemin != wal => page_a_page(avant, apres, &mut || false),
                    None if *chemin != wal => vec![0; apres.len()],
                    _ => apres.clone(),
                };
                let cible = base.join(chemin);
                std::fs::create_dir_all(cible.parent().unwrap()).unwrap();
                std::fs::write(cible, garde).unwrap();
            }
        };
        let mut fin = scene.fin.clone();
        fin.get_mut(&wal).unwrap().extend(&reste);
        couper(&scene.checkpoint, &fin);
        let db = ObrainDB::open(&base).unwrap_or_else(|e| panic!("{nom} : {e}"));
        pareil(nom, &photo(&db), &scene.attendu);
        let ouverte = fichiers(&base);
        let s = db.session();
        for i in 0..20 {
            let requete = format!("INSERT (:Seconde {{i: {}, vie: 'neuve {i}'}})", 7000 + i);
            s.execute(&requete).unwrap();
        }
        s.execute("MATCH (a:A) SET a.v = 77, a.second = true")
            .unwrap();
        let attendu = photo(&db);
        let apres = fichiers(&base);
        drop(s);
        drop(db);
        couper(&ouverte, &apres);
        let db = ObrainDB::open(&base).unwrap_or_else(|e| panic!("{nom}, encore : {e}"));
        pareil(&format!("{nom}, encore"), &photo(&db), &attendu);
        assert_eq!(
            base.join("substrate.wal.abime").exists(),
            nom == "octets faux"
        );
    }
}
