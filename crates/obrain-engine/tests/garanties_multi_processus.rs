//! Ce que l'écriture partagée garantit à plusieurs processus ouverts EN MÊME TEMPS.
//!
//! Chaque écrivain est un vrai processus, tenu ouvert et commandé ligne à ligne : c'est ce qu'un
//! pair a en mémoire (contraintes, types, index) qui est éprouvé, pas ce qu'il relit en s'ouvrant.
#![cfg(all(feature = "cypher", feature = "algos", unix))] // `CALL` vient avec `algos`

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use obrain_common::types::Value;
use obrain_common::utils::panne;
use obrain_core::graph::{Direction, GraphStore};
use obrain_engine::ObrainDB;

const BASE: &str = "OBRAIN_TEST_GARANTIES_BASE";
/// Le pas d'écriture auquel le processus mourra, à compter de son ouverture.
const PAS: &str = "OBRAIN_TEST_GARANTIES_PAS";
/// Le processus ouvre la base pour lui seul.
const EXCLUSIF: &str = "OBRAIN_TEST_GARANTIES_EXCLUSIF";

const SEUIL_ORDINAIRE: u64 = 8 << 20;

/// Un écrivain partagé dans son processus.
struct Pair {
    processus: Child,
    vers: ChildStdin,
    depuis: BufReader<ChildStdout>,
}

impl Pair {
    fn ouvrir(base: &Path) -> Self {
        Self::ouvrir_avec(base, SEUIL_ORDINAIRE)
    }

    /// `seuil` : la taille du WAL, en octets, à partir de laquelle un checkpoint le vide.
    fn ouvrir_avec(base: &Path, seuil: u64) -> Self {
        Self::lancer(Command::new(std::env::current_exe().unwrap()), base, seuil)
    }

    /// Un écrivain exclusif dans son processus.
    fn exclusif(base: &Path, seuil: u64) -> Self {
        let mut commande = Command::new(std::env::current_exe().unwrap());
        commande.env(EXCLUSIF, "1");
        Self::lancer(commande, base, seuil)
    }

    fn lancer(commande: Command, base: &Path, seuil: u64) -> Self {
        let mut pair = Self::demarrer(commande, base, seuil);
        assert_eq!(pair.lire(), "prêt");
        pair
    }

    /// S'ouvre et se referme en mourant au pas `n` ; `false` s'il a survécu.
    fn meurt_au_pas(partage: bool, base: &Path, n: u64) -> bool {
        let mut commande = Command::new(std::env::current_exe().unwrap());
        commande.env(PAS, n.to_string());
        if !partage {
            commande.env(EXCLUSIF, "1");
        }
        let mut pair = Self::demarrer(commande, base, SEUIL_ORDINAIRE);
        drop(pair.vers);
        !pair.processus.wait().unwrap().success()
    }

    fn demarrer(mut commande: Command, base: &Path, seuil: u64) -> Self {
        let mut processus = commande
            .args(["--exact", "un_pair", "--nocapture"])
            .env(BASE, base)
            .env("OBRAIN_WAL_CHECKPOINT_BYTES", seuil.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        Self {
            vers: processus.stdin.take().unwrap(),
            depuis: BufReader::new(processus.stdout.take().unwrap()),
            processus,
        }
    }

    fn envoyer(&mut self, ordre: &str) {
        writeln!(self.vers, "{ordre}").unwrap();
    }

    /// La prochaine réponse : ce qui suit `»` (le reste est au harnais de test).
    fn lire(&mut self) -> String {
        loop {
            let mut ligne = String::new();
            assert_ne!(self.depuis.read_line(&mut ligne).unwrap(), 0, "pair mort");
            if let Some((_, suite)) = ligne.split_once('»') {
                return suite.trim().to_string();
            }
        }
    }

    fn dire(&mut self, ordre: &str) -> String {
        self.envoyer(ordre);
        self.lire()
    }

    fn gql(&mut self, requete: &str) -> String {
        self.dire(&format!("gql {requete}"))
    }

    /// Une requête seule qui doit passer.
    fn joue(&mut self, requete: &str) -> String {
        let r = self.dire(&format!("seule {requete}"));
        assert!(!r.starts_with('!'), "{requete} : {r}");
        r
    }

    fn refuse(&mut self, requete: &str) -> String {
        let r = self.dire(&format!("seule {requete}"));
        assert!(r.starts_with('!'), "{requete} devait être refusée : {r}");
        r
    }

    fn finir(mut self) {
        drop(self.vers);
        assert!(self.processus.wait().unwrap().success());
    }

    /// Attend qu'il meure de l'ordre donné.
    fn mourir(mut self, ordre: &str) {
        self.envoyer(ordre);
        assert!(!self.processus.wait().unwrap().success(), "{ordre}");
    }

    /// Joue l'ordre, ou en meurt : `false`.
    fn survit(&mut self, ordre: &str) -> bool {
        self.envoyer(ordre);
        loop {
            let mut ligne = String::new();
            if self.depuis.read_line(&mut ligne).unwrap() == 0 {
                self.processus.wait().unwrap();
                return false;
            }
            if let Some((_, suite)) = ligne.split_once('»') {
                assert_eq!(suite.trim(), "", "{ordre}");
                return true;
            }
        }
    }

    fn tuer(mut self) {
        self.processus.kill().unwrap();
        self.processus.wait().unwrap();
    }
}

fn texte(r: obrain_common::utils::error::Result<obrain_engine::database::QueryResult>) -> String {
    match r {
        Ok(r) => (r.rows.iter())
            .map(|l| l.iter().map(dit).collect::<Vec<_>>().join(","))
            .collect::<Vec<_>>()
            .join(";"),
        Err(e) => format!("! {}", e.to_string().replace('\n', " ")),
    }
}

fn dit(v: &Value) -> String {
    match v {
        Value::Int64(i) => i.to_string(),
        Value::String(s) => s.to_string(),
        autre => format!("{autre:?}"),
    }
}

/// Le côté enfant ; sans `BASE`, ce test n'a rien à faire.
#[test]
fn un_pair() {
    let Ok(base) = std::env::var(BASE) else {
        return;
    };
    let repondre = |mot: &str| {
        println!("»{mot}");
        std::io::stdout().flush().unwrap();
    };
    if let Ok(pas) = std::env::var(PAS) {
        panne::armer_arret_au_pas(pas.parse().unwrap());
    }
    let db = if std::env::var_os(EXCLUSIF).is_some() {
        ObrainDB::open(base).unwrap()
    } else {
        ObrainDB::open_shared_write(base).unwrap()
    };
    let mut tenue = db.session();
    repondre("prêt");
    for ordre in std::io::stdin().lines() {
        let ordre = ordre.unwrap();
        let (verbe, reste) = ordre.split_once(' ').unwrap_or((&ordre, ""));
        let vide = |r: obrain_common::utils::error::Result<()>| match r {
            Ok(()) => String::new(),
            Err(e) => format!("! {e}"),
        };
        repondre(&match verbe {
            "seule" => texte(db.session().execute_cypher(reste)),
            "commencer" => vide(tenue.begin_transaction()),
            "tenue" => texte(tenue.execute_cypher(reste)),
            "valider" => vide(tenue.commit()),
            "annuler" => vide(tenue.rollback()),
            "checkpoint" => vide(db.checkpoint()),
            "gql" => texte(db.execute(reste)),
            // `dans N requête` : seule, N microsecondes plus tard.
            "dans" => {
                let (n, requete) = reste.split_once(' ').unwrap();
                std::thread::sleep(std::time::Duration::from_micros(n.parse().unwrap()));
                texte(db.session().execute_cypher(requete))
            }
            // `deux A | B` : dans une transaction.
            "deux" => {
                let mut session = db.session();
                session.begin_transaction().unwrap();
                let jouees =
                    (reste.split(" | ")).try_for_each(|q| session.execute_cypher(q).map(|_| ()));
                match jouees {
                    Ok(()) => vide(session.commit()),
                    Err(e) => {
                        session.rollback().unwrap();
                        format!("! {e}")
                    }
                }
            }
            // `defaire A | B` : dans une transaction, puis annulées.
            "defaire" => {
                let mut session = db.session();
                session.begin_transaction().unwrap();
                for q in reste.split(" | ") {
                    session.execute_cypher(q).unwrap();
                }
                vide(session.rollback())
            }
            // `chaque DE A requête` : `{i}` prend chaque valeur ; rend le nombre de réussites.
            "chaque" | "chaque_detail" => {
                let mut mots = reste.splitn(3, ' ');
                let de: usize = mots.next().unwrap().parse().unwrap();
                let a: usize = mots.next().unwrap().parse().unwrap();
                let requete = mots.next().unwrap();
                let faits = (de..a)
                    .filter(|i| {
                        let q = requete.replace("{i}", &i.to_string());
                        match db.session().execute_cypher(&q) {
                            Ok(_) => true,
                            Err(e) => {
                                if verbe == "chaque_detail" {
                                    eprintln!(
                                        "merge relation: pid={} key={i} error={e:?}",
                                        std::process::id()
                                    );
                                }
                                false
                            }
                        }
                    })
                    .count();
                faits.to_string()
            }
            "banque" => {
                let mut mots = reste.split(' ').map(|m| m.parse::<u64>().unwrap());
                banque(&db, mots.next().unwrap(), mots.next().unwrap())
            }
            "index" => par_l_index(&db),
            // Le processus s'arrêtera là, comme tué.
            "panne" => {
                panne::armer_arret_tx(match reste {
                    "déchaînée" => panne::PointTx::AreteDechainee,
                    "revenue" => panne::PointTx::AreteRevenue,
                    _ => panic!("{reste}"),
                });
                String::new()
            }
            // Il mourra à ce pas-là d'écriture, à compter d'ici ; 0 : il vivra.
            "pas" => {
                panne::armer_arret_au_pas(reste.parse().unwrap());
                String::new()
            }
            _ => panic!("{ordre}"),
        });
    }
    drop(tenue);
    db.close().unwrap();
}

fn base(dossier: &tempfile::TempDir, requetes: &[&str]) -> PathBuf {
    let base = dossier.path().join("base");
    let db = ObrainDB::open(&base).unwrap();
    for requete in requetes {
        db.session().execute_cypher(requete).unwrap();
    }
    db.close().unwrap();
    base
}

const PAIRS: usize = 4;

/// Tous les pairs jouent le même ordre en même temps ; rend leurs réponses.
fn ensemble(pairs: &mut [Pair], ordre: impl Fn(usize) -> String) -> Vec<String> {
    for (i, pair) in pairs.iter_mut().enumerate() {
        pair.envoyer(&ordre(i));
    }
    pairs.iter_mut().map(Pair::lire).collect()
}

#[test]
fn une_valeur_unique_ne_se_cree_qu_une_fois() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &["CREATE CONSTRAINT u FOR (n:U) REQUIRE n.k IS UNIQUE"],
    );
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
    let faits = ensemble(&mut pairs, |i| {
        format!("chaque 0 300 CREATE (:U {{k: {{i}}, par: {i}}})")
    });
    let vus = pairs[0].joue("MATCH (n:U) RETURN count(n), count(DISTINCT n.k)");
    let total: usize = faits.iter().map(|f| f.parse::<usize>().unwrap()).sum();
    assert_eq!((vus.as_str(), total), ("300,300", 300), "{faits:?}");
    pairs.into_iter().for_each(Pair::finir);
}

#[test]
fn merge_ne_cree_qu_une_fois() {
    for contrainte in [true, false] {
        let dossier = tempfile::tempdir().unwrap();
        let base = base(
            &dossier,
            if contrainte {
                &["CREATE CONSTRAINT m FOR (n:M) REQUIRE n.k IS UNIQUE"][..]
            } else {
                &["CREATE (:Autre)"][..]
            },
        );
        let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
        let faits = ensemble(&mut pairs, |_| {
            "chaque 0 200 MERGE (n:M {k: {i}}) ON CREATE SET n.c = 1 ON MATCH SET n.c = n.c + 1"
                .into()
        });
        let vus = pairs[0].joue("MATCH (n:M) RETURN count(n), count(DISTINCT n.k), sum(n.c)");
        assert_eq!(vus, "200,200,800", "contrainte {contrainte}, {faits:?}");
        pairs.into_iter().for_each(Pair::finir);
    }
}

/// Une contrainte créée pendant que d'autres écrivent : si elle est acceptée, elle tient.
#[test]
fn une_contrainte_creee_en_plein_trafic_tient() {
    const MANCHES: usize = 60;
    let dossier = tempfile::tempdir().unwrap();
    let base = base(&dossier, &["CREATE (:Autre)"]);
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
    let (mut acceptees, mut refusees) = (0, 0);
    for m in 0..MANCHES {
        let reponses = ensemble(&mut pairs, |i| match i {
            // Un peu plus tard à chaque manche : avant, pendant, après les écritures.
            0 => format!(
                "dans {} CREATE CONSTRAINT c{m} FOR (n:C{m}) REQUIRE n.k IS UNIQUE",
                (m % 20) * 150
            ),
            // Certains en une requête, d'autres en deux, dans une transaction.
            1 => format!("chaque 0 3 CREATE (:C{m} {{k: {{i}}}})"),
            _ => format!("deux CREATE (:C{m} {{k: 0}}) | CREATE (:C{m} {{k: {i}}})"),
        });
        let doubles = pairs[m % PAIRS].joue(&format!(
            "MATCH (n:C{m}) WITH n.k AS k, count(*) AS c WHERE c > 1 RETURN count(k)"
        ));
        if reponses[0].starts_with('!') {
            refusees += 1;
        } else {
            acceptees += 1;
            assert_eq!(doubles, "0", "manche {m} : {reponses:?}");
            // Et elle vaut chez tous.
            for pair in &mut pairs {
                pair.joue(&format!("MERGE (:C{m} {{k: 0}})"));
                pair.refuse(&format!("CREATE (:C{m} {{k: 0}})"));
            }
        }
    }
    eprintln!("contraintes acceptées {acceptees}, refusées {refusees}");
    pairs.into_iter().for_each(Pair::finir);
}

/// Une valeur unique ne se double pas non plus quand on la change, ni quand un nœud qui la
/// porte prend l'étiquette.
#[test]
fn une_valeur_unique_ne_se_prend_pas_a_deux() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &[
            "CREATE CONSTRAINT u FOR (n:U) REQUIRE n.k IS UNIQUE",
            "UNWIND range(0, 3) AS p UNWIND range(0, 99) AS i \
             CREATE (:U {p: p, i: i, k: 1000 + p * 1000 + i}), (:L {p: p, i: i, k: 9000 + i})",
        ],
    );
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
    // Chacun a son nœud, tous veulent la même valeur.
    let changees = ensemble(&mut pairs, |p| {
        format!("chaque 0 100 MATCH (n:U {{p: {p}, i: {{i}}}}) SET n.k = {{i}}")
    });
    let etiquetees = ensemble(&mut pairs, |p| {
        format!("chaque 0 100 MATCH (n:L {{p: {p}, i: {{i}}}}) SET n:U")
    });
    let total =
        |faits: &[String]| -> usize { faits.iter().map(|f| f.parse::<usize>().unwrap()).sum() };
    assert_eq!(total(&changees), 100, "{changees:?}");
    assert_eq!(total(&etiquetees), 100, "{etiquetees:?}");
    for pair in &mut pairs {
        assert_eq!(
            pair.joue("MATCH (n:U) RETURN count(n), count(DISTINCT n.k)"),
            "500,500"
        );
    }
    pairs.into_iter().for_each(Pair::finir);
}

#[test]
fn merge_d_une_relation_ne_la_cree_qu_une_fois() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &[
            "CREATE (:A)",
            "UNWIND range(0, 149) AS i CREATE (:B {k: i})",
        ],
    );
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
    let faits = ensemble(&mut pairs, |_| {
        "chaque_detail 0 150 MATCH (a:A), (b:B {k: {i}}) MERGE (a)-[r:R]->(b) \
         ON CREATE SET r.c = 1 ON MATCH SET r.c = r.c + 1"
            .into()
    });
    // Preserve the live oracle and also distinguish stale projection from
    // persistent refusal/loss. Collect all views before asserting, so children
    // finish normally even when a write or aggregate is incorrect.
    let aggregate = "MATCH (:A)-[r:R]->(b:B) RETURN count(r), count(DISTINCT b), sum(r.c)";
    let details = "MATCH (:A)-[r:R]->(b:B) RETURN b.k, r.c";
    let mut vus = Vec::new();
    let mut cles = Vec::new();
    for pair in &mut pairs {
        vus.push(pair.dire(&format!("seule {aggregate}")));
        cles.push(pair.dire(&format!("seule {details}")));
    }
    pairs.into_iter().for_each(Pair::finir);
    let db = ObrainDB::open(&base).unwrap();
    let froid = texte(db.session().execute_cypher(aggregate));
    let cles_froides = texte(db.session().execute_cypher(details));
    db.close().unwrap();
    eprintln!("merge relation: receipts={faits:?}, live={vus:?}, cold={froid}");
    let mut attendu: Vec<String> = (0..150).map(|k| format!("{k},4")).collect();
    attendu.sort_unstable();
    for (i, vue) in cles
        .iter()
        .chain(std::iter::once(&cles_froides))
        .enumerate()
    {
        let mut lignes: Vec<&str> = vue.split(';').collect();
        lignes.sort_unstable();
        let missing: Vec<_> = attendu
            .iter()
            .filter(|k| !lignes.contains(&k.as_str()))
            .collect();
        let extra: Vec<_> = lignes
            .iter()
            .filter(|k| attendu.binary_search(&k.to_string()).is_err())
            .collect();
        eprintln!("merge relation: view={i} missing={missing:?} extra={extra:?}");
    }
    for vue in &vus {
        assert_eq!(vue, "150,150,600", "{faits:?}");
    }
    assert_eq!(froid, "150,150,600", "{faits:?}");
    assert_eq!(faits, vec!["150"; PAIRS]);
    for vue in cles.iter().chain(std::iter::once(&cles_froides)) {
        let mut lignes: Vec<&str> = vue.split(';').collect();
        lignes.sort_unstable();
        assert_eq!(
            lignes,
            attendu.iter().map(String::as_str).collect::<Vec<_>>()
        );
    }
}

/// Un index bâti chez l'un sait ce que les autres écrivent, segment du WAL vidé ou non.
fn par_l_index(db: &ObrainDB) -> String {
    let compter = |q: &str| {
        texte(db.session().execute_cypher(q))
            .parse::<u64>()
            .unwrap()
    };
    for (etiquette, cle, valeurs) in [
        (
            "Billet",
            "cle",
            (0..150).chain(1000..1150).collect::<Vec<_>>(),
        ),
        ("Jour", "n", (0..10).collect()),
        ("Compte", "n", (0..COMPTES).collect()),
    ] {
        let vus: u64 = (valeurs.iter())
            .map(|v| {
                compter(&format!(
                    "MATCH (x:{etiquette} {{{cle}: {v}}}) RETURN count(x)"
                ))
            })
            .sum();
        let tous = compter(&format!("MATCH (x:{etiquette}) RETURN count(x)"));
        if vus != tous {
            return format!("{etiquette} : {vus} par l'index, {tous} en tout");
        }
        // L'index des étiquettes désigne les mêmes nœuds que la zone, relue en entier.
        let sub = db.substrate_handle().unwrap();
        let (designes, portes) = (
            sub.nodes_by_label(etiquette),
            sub.nodes_by_label_balayage(etiquette),
        );
        if designes != portes || !sub.diagnostic_index_labels().construit {
            return format!("{etiquette} : {designes:?} par l'index, {portes:?} dans la zone");
        }
        // Un degré est le nombre de relations que l'on parcourt.
        for id in portes {
            for (sens, comptes) in [
                (
                    Direction::Outgoing,
                    [Some("TIENT"), None].map(|t| GraphStore::out_degree_by_type(&*sub, id, t)),
                ),
                (
                    Direction::Incoming,
                    [Some("TIENT"), None].map(|t| GraphStore::in_degree_by_type(&*sub, id, t)),
                ),
            ] {
                let types: Vec<_> = (sub.edges_from(id, sens).into_iter())
                    .map(|(_, arete)| GraphStore::edge_type(&*sub, arete).unwrap_or_default())
                    .collect();
                let tenues = types.iter().filter(|t| t.as_str() == "TIENT").count();
                if comptes != [tenues, types.len()] {
                    return format!("{id:?} {sens:?} : degrés {comptes:?}, relations {types:?}");
                }
            }
        }
    }
    "d'accord".into()
}

const COMPTES: u64 = 24;
const SOLDE: u64 = 1000;

/// Des écritures tirées au hasard. Rend combien ont été validées.
fn banque(db: &ObrainDB, graine: u64, combien: u64) -> String {
    let mut etat = graine.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut hasard = |n: u64| {
        etat ^= etat << 13;
        etat ^= etat >> 7;
        etat ^= etat << 17;
        etat % n
    };
    let (mut validees, mut conflits) = (0, 0);
    for tour in 0..combien {
        let (a, v) = (hasard(COMPTES), hasard(50));
        let b = (a + 1 + hasard(COMPTES - 1)) % COMPTES;
        let cle = hasard(150);
        let genre = hasard(100);
        let requetes: Vec<String> = match genre {
            0..=39 => vec![
                format!("MATCH (c:Compte {{n: {a}}}) SET c.solde = c.solde - {v}"),
                format!("MATCH (c:Compte {{n: {b}}}) SET c.solde = c.solde + {v}"),
            ],
            40..=54 => vec![format!(
                "MATCH (a:Compte {{n: {a}}}), (b:Compte {{n: {b}}}) \
                 SET a.solde = a.solde - {v}, b.solde = b.solde + {v}"
            )],
            55..=69 => vec![
                format!(
                    "CREATE (:Billet {{cle: {cle}, long: '{}'}})",
                    "x".repeat(300)
                ),
                format!(
                    "MATCH (b:Billet {{cle: {cle}}}), (c:Compte {{n: {a}}}) CREATE (c)-[:TIENT]->(b)"
                ),
            ],
            70..=79 => vec![format!("MATCH (b:Billet {{cle: {cle}}}) DETACH DELETE b")],
            // Change de clé, et y revient : le dernier mot seul compte.
            80..=87 => vec![
                format!("MATCH (b:Billet {{cle: {cle}}}) SET b.cle = {}", 1000 + cle),
                format!(
                    "MATCH (b:Billet {{cle: {}}}) SET b.cle = {}",
                    1000 + cle,
                    (cle + 1) % 150
                ),
            ],
            88..=93 => vec![format!(
                "MERGE (j:Jour {{n: {}}}) ON CREATE SET j.vu = 1 ON MATCH SET j.vu = j.vu + 1",
                cle % 10
            )],
            _ => {
                if tour % 3 == 0 {
                    db.checkpoint().unwrap();
                }
                continue;
            }
        };
        let mut session = db.session();
        session.begin_transaction().unwrap();
        let jouees = requetes
            .iter()
            .try_for_each(|q| session.execute_cypher(q).map(|_| ()));
        let abandon = hasard(10) == 0;
        let rendu = match jouees {
            Ok(()) if !abandon => session.commit(),
            autre => {
                session.rollback().unwrap();
                autre
            }
        };
        match rendu {
            Ok(()) => validees += 1,
            Err(e) => {
                let e = e.to_string();
                assert!(
                    e.contains("onflict") || e.contains("UNIQUE"),
                    "{requetes:?} : {e}"
                );
                conflits += 1;
            }
        }
    }
    format!("{validees} {conflits}")
}

/// Ce qui est vrai quand tous se taisent, quoi qu'il se soit passé.
fn invariants() -> [(&'static str, String); 7] {
    [
        (
            "MATCH (c:Compte) RETURN count(c), sum(c.solde)",
            format!("{COMPTES},{}", COMPTES * SOLDE),
        ),
        (
            "MATCH (b:Billet) WITH b.cle AS k, count(*) AS n WHERE n > 1 RETURN count(k)",
            "0".into(),
        ),
        // Créés ensemble : un billet a toujours un compte, et un seul.
        (
            "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) RETURN count(b)",
            "0".into(),
        ),
        (
            "MATCH (:Compte)-[t:TIENT]->(b) WITH b, count(t) AS n WHERE n > 1 RETURN count(b)",
            "0".into(),
        ),
        (
            "MATCH (j:Jour) WITH j.n AS k, count(*) AS n WHERE n > 1 RETURN count(k)",
            "0".into(),
        ),
        // Une relation ne survit pas à son nœud.
        (
            "MATCH ()-[t:TIENT]->() WITH count(t) AS toutes \
             OPTIONAL MATCH (:Compte)-[t:TIENT]->(b:Billet) \
             WITH toutes, count(b) AS entieres RETURN toutes - entieres",
            "0".into(),
        ),
        (
            "MATCH (b:Billet) WHERE size(b.long) <> 300 RETURN count(b)",
            "0".into(),
        ),
    ]
}

const TOTAUX: [&str; 3] = [
    "MATCH (b:Billet) RETURN count(b), sum(b.cle)",
    "MATCH ()-[t:TIENT]->() RETURN count(t)",
    "MATCH (j:Jour) RETURN count(j), sum(j.vu)",
];

/// Quatre processus écrivent au hasard ; à chaque manche l'un meurt en plein trafic, un autre
/// prend sa place. Une graine impaire vide le WAL sans cesse, une paire presque jamais.
#[test]
fn au_hasard_avec_des_morts() {
    let premiere = nombre("OBRAIN_TEST_GRAINE", 7);
    for graine in premiere..premiere + nombre("OBRAIN_TEST_GRAINES", 2) {
        au_hasard(graine, nombre("OBRAIN_TEST_MANCHES", 4));
    }
}

/// Ce que vaut une graine : la taille du WAL qui le vide, et la base de départ.
fn depart(dossier: &tempfile::TempDir, graine: u64) -> (u64, PathBuf) {
    let seuil = if graine % 2 == 1 {
        64 << 10
    } else {
        SEUIL_ORDINAIRE
    };
    // Une graine sur trois : soixante-quatre étiquettes d'abord, et celles du test n'ont plus de
    // bit dans l'enregistrement du nœud.
    let bits = if graine.is_multiple_of(3) {
        format!(
            ":Bit{}",
            (0..64)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(":Bit")
        )
    } else {
        ":Autre".to_string()
    };
    let base = base(
        dossier,
        &[
            &format!("CREATE ({bits})"),
            "CREATE CONSTRAINT b FOR (n:Billet) REQUIRE n.cle IS UNIQUE",
            &format!(
                "UNWIND range(0, {}) AS i CREATE (:Compte {{n: i, solde: {SOLDE}}})",
                COMPTES - 1
            ),
        ],
    );
    (seuil, base)
}

fn nombre(nom: &str, sinon: u64) -> u64 {
    std::env::var(nom).map_or(sinon, |v| v.parse().unwrap())
}

/// Un écrivain exclusif écrit au hasard et meurt en plein trafic ; un lecteur, puis le suivant,
/// trouvent une base entière. Tué entre deux, partagé ou exclusif, c'est pareil.
#[test]
fn un_exclusif_tue_ne_laisse_rien_a_moitie() {
    let premiere = nombre("OBRAIN_TEST_GRAINE", 7);
    for graine in premiere..premiere + nombre("OBRAIN_TEST_GRAINES", 2) {
        let dossier = tempfile::tempdir().unwrap();
        let (seuil, base) = depart(&dossier, graine);
        for m in 0..nombre("OBRAIN_TEST_MANCHES", 6) {
            let ou = format!("graine {graine}, manche {m}");
            let mut seul = if m % 3 == 2 {
                Pair::ouvrir_avec(&base, seuil)
            } else {
                Pair::exclusif(&base, seuil)
            };
            for (requete, voulu) in invariants() {
                assert_eq!(seul.joue(requete), voulu, "{ou}, repris : {requete}");
            }
            assert_eq!(seul.dire("index"), "d'accord", "{ou}, repris");
            seul.envoyer(&format!("banque {} 5000", graine * 1000 + m));
            std::thread::sleep(std::time::Duration::from_millis(
                5 + (graine * 37 + m * 61) % 150,
            ));
            seul.tuer();
            let lecteur = ObrainDB::open_read_only(&base).unwrap();
            for (requete, voulu) in invariants() {
                let lu = texte(lecteur.session().execute_cypher(requete));
                assert_eq!(lu, voulu, "{ou}, lecteur : {requete}");
            }
            assert_eq!(par_l_index(&lecteur), "d'accord", "{ou}, lecteur");
        }
    }
}

fn au_hasard(graine: u64, manches: u64) {
    let dossier = tempfile::tempdir().unwrap();
    let (seuil, base) = depart(&dossier, graine);
    let ouvrir = || Pair::ouvrir_avec(&base, seuil);
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| ouvrir()).collect();
    // Ouvert avant le trafic, il le suit jusqu'au bout.
    let fidele = ObrainDB::open_read_only(&base).unwrap();
    for m in 0..manches {
        for (i, pair) in pairs.iter_mut().enumerate() {
            pair.envoyer(&format!("banque {} 250", graine * 1000 + m * 10 + i as u64));
        }
        std::thread::sleep(std::time::Duration::from_millis(
            20 + (graine * 37 + m * 61) % 200,
        ));
        pairs.remove(m as usize % PAIRS).tuer();
        pairs.push(ouvrir());
        let faits: Vec<String> = pairs[..PAIRS - 1].iter_mut().map(Pair::lire).collect();
        let mut totaux = Vec::new();
        for (i, pair) in pairs.iter_mut().enumerate() {
            let ou = format!("graine {graine}, manche {m}, pair {i} {faits:?}");
            for (requete, voulu) in invariants() {
                assert_eq!(pair.joue(requete), voulu, "{ou} : {requete}");
            }
            assert_eq!(pair.dire("index"), "d'accord", "{ou}");
            totaux.push(TOTAUX.map(|q| pair.joue(q)));
        }
        assert!(
            totaux.windows(2).all(|t| t[0] == t[1]),
            "graine {graine}, manche {m} : {totaux:?}"
        );
        let neuf = ObrainDB::open_read_only(&base).unwrap();
        for (lecteur, qui) in [(&fidele, "fidèle"), (&neuf, "neuf")] {
            let ou = format!("graine {graine}, manche {m}, lecteur {qui}");
            let lu = |requete: &str| texte(lecteur.session().execute_cypher(requete));
            assert_eq!(TOTAUX.map(lu), totaux[0], "{ou}");
            for (requete, voulu) in invariants() {
                assert_eq!(lu(requete), voulu, "{ou} : {requete}");
            }
            assert_eq!(par_l_index(lecteur), "d'accord", "{ou}");
        }
    }
    drop(fidele);
    let totaux = TOTAUX.map(|q| pairs[0].joue(q));
    pairs.into_iter().for_each(Pair::finir);
    let db = ObrainDB::open(&base).unwrap();
    for (requete, voulu) in invariants() {
        let lu = texte(db.session().execute_cypher(requete));
        assert_eq!(lu, voulu, "graine {graine}, rouverte : {requete}");
    }
    assert_eq!(par_l_index(&db), "d'accord", "graine {graine}, rouverte");
    assert_eq!(
        TOTAUX.map(|q| texte(db.session().execute_cypher(q))),
        totaux,
        "graine {graine}, rouverte"
    );
    db.close().unwrap();
}

/// Sans relâche ni mort : le WAL se vide quand même.
#[test]
fn un_trafic_continu_n_empeche_pas_le_checkpoint() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &[&format!(
            "UNWIND range(0, {}) AS i CREATE (:Compte {{n: i, solde: {SOLDE}}})",
            COMPTES - 1
        )],
    );
    const SEUIL: u64 = 100_000;
    let mut pairs: Vec<Pair> = (0..PAIRS)
        .map(|_| Pair::ouvrir_avec(&base, SEUIL))
        .collect();
    for (i, pair) in pairs.iter_mut().enumerate() {
        pair.envoyer(&format!("banque {} 2500", 100 + i));
    }
    let wal = base.join("substrate.wal");
    let fini = std::sync::atomic::AtomicBool::new(false);
    let plus_grand = std::thread::scope(|s| {
        let mesure = s.spawn(|| {
            let mut plus_grand = 0;
            while !fini.load(std::sync::atomic::Ordering::Relaxed) {
                plus_grand = plus_grand.max(std::fs::metadata(&wal).unwrap().len());
                std::thread::sleep(std::time::Duration::from_millis(2));
            }
            plus_grand
        });
        let faits: Vec<String> = pairs.iter_mut().map(Pair::lire).collect();
        fini.store(true, std::sync::atomic::Ordering::Relaxed);
        eprintln!("{faits:?}");
        mesure.join().unwrap()
    });
    eprintln!("WAL au plus grand : {plus_grand} octets");
    assert!(plus_grand < 10 * SEUIL, "{plus_grand} octets");
    let voulu = format!("{},{}", COMPTES, COMPTES * SOLDE);
    for pair in &mut pairs {
        assert_eq!(
            pair.joue("MATCH (c:Compte) RETURN count(c), sum(c.solde)"),
            voulu
        );
    }
    pairs.into_iter().for_each(Pair::finir);
}

/// Types, contraintes, procédures : ce que l'un déclare vaut chez les autres déjà ouverts, et
/// pour qui rouvre.
#[test]
fn un_type_change_vaut_chez_tous_et_apres() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(&dossier, &["CREATE (:Autre {k: 1})"]);
    let (mut a, mut b) = (Pair::ouvrir(&base), Pair::ouvrir(&base));
    for ordre in [
        "CREATE NODE TYPE Capteur (id INTEGER NOT NULL)",
        "ALTER NODE TYPE Capteur ADD PROPERTY lieu STRING NOT NULL",
        "CREATE EDGE TYPE MESURE (pas INTEGER)",
        "ALTER EDGE TYPE MESURE ADD PROPERTY seuil FLOAT",
        "CREATE GRAPH TYPE plan (NODE TYPE Piece (n INTEGER))",
        "ALTER GRAPH TYPE plan ADD NODE TYPE Capteur",
        "CREATE SCHEMA essai",
        "CREATE PROCEDURE uns() RETURNS (n INT) AS { MATCH (a:Autre) RETURN count(a) AS n }",
    ] {
        let dit = a.gql(ordre);
        assert!(!dit.starts_with('!'), "{ordre} : {dit}");
    }
    let verifier = |dire: &mut dyn FnMut(&str) -> String, ou: &str| {
        let types = dire("SHOW NODE TYPES") + &dire("SHOW EDGE TYPES") + &dire("SHOW SCHEMAS");
        for mot in ["Capteur", "lieu", "MESURE", "seuil", "Piece", "essai"] {
            assert!(types.contains(mot), "{ou} : {mot} absent de {types}");
        }
        let plan = dire("SHOW GRAPH TYPES");
        assert!(plan.contains("Piece, Capteur"), "{ou} : {plan}");
        let sans_lieu = dire("INSERT (:Capteur {id: 1})");
        assert!(sans_lieu.starts_with('!'), "{ou} : {sans_lieu}");
        assert_eq!(dire("CALL uns() YIELD n RETURN n"), "1", "{ou}");
    };
    verifier(&mut |q| b.gql(q), "chez un pair déjà ouvert");
    a.finir();
    b.finir();
    let db = ObrainDB::open(&base).unwrap();
    verifier(&mut |q| texte(db.execute(q)), "rouverte");
    db.close().unwrap();
}

#[test]
fn ce_qu_un_pair_declare_vaut_pour_les_autres() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(&dossier, &["CREATE (:V {k: 1})"]);
    let (mut a, mut b) = (Pair::ouvrir(&base), Pair::ouvrir(&base));
    a.joue("CREATE CONSTRAINT v FOR (n:V) REQUIRE n.k IS UNIQUE");
    let doublon = b.dire("seule CREATE (:V {k: 1})");
    let vues = b.dire("seule SHOW CONSTRAINTS");
    a.joue("CREATE CONSTRAINT w FOR (n:W) REQUIRE n.k IS NOT NULL");
    let nul = b.dire("seule CREATE (:W {z: 1})");
    a.joue("DROP CONSTRAINT v");
    let apres = b.dire("seule CREATE (:V {k: 1})");
    assert!(
        doublon.starts_with('!') && nul.starts_with('!') && !apres.starts_with('!'),
        "doublon {doublon}\ncontraintes {vues}\nnul {nul}\naprès DROP {apres}"
    );
    a.finir();
    b.finir();
}

/// Un écrivain meurt en supprimant une relation, ou en la rétablissant : elle est là pour tous,
/// et ce qui la suivait dans les chaînes de ses deux bouts aussi.
#[test]
fn une_suppression_interrompue_se_defait_entiere() {
    let vues = [
        "MATCH ()-[t:TIENT]->() RETURN count(t)",
        "MATCH (c:Compte) MATCH (c)-[t:TIENT]->(b) RETURN count(t), sum(t.k)",
        "MATCH (b:Billet) MATCH (b)<-[t:TIENT]-(c) RETURN count(t), sum(t.k)",
    ];
    for ou in ["annoncée", "déchaînée", "revenue"] {
        for k in 0..9 {
            let dossier = tempfile::tempdir().unwrap();
            let base = base(
                &dossier,
                &[
                    "UNWIND range(0, 2) AS i CREATE (:Compte {n: i}), (:Billet {n: i})",
                    "MATCH (c:Compte), (b:Billet) WITH c, b ORDER BY c.n, b.n \
                     CREATE (c)-[:TIENT {k: 3 * c.n + b.n}]->(b)",
                ],
            );
            let supprimer = format!(
                "tenue MATCH (:Compte {{n: {}}})-[t:TIENT]->(:Billet {{n: {}}}) DELETE t",
                k / 3,
                k % 3
            );
            let mut temoin = Pair::ouvrir(&base);
            let avant = vues.map(|q| temoin.joue(q));
            assert_eq!(avant, ["9", "9,36", "9,36"]);
            let mut mort = Pair::ouvrir(&base);
            assert_eq!(mort.dire("commencer"), "");
            match ou {
                "déchaînée" => {
                    mort.dire("panne déchaînée");
                    mort.mourir(&supprimer);
                }
                "revenue" => {
                    mort.dire(&supprimer);
                    mort.dire("panne revenue");
                    mort.mourir("annuler");
                }
                _ => {
                    mort.dire(&supprimer);
                    mort.tuer();
                }
            }
            // Un lecteur ne la rétablit pas : il lit comme si elle n'avait pas bougé.
            let lecteur = ObrainDB::open_read_only(&base).unwrap();
            let lues = vues.map(|q| texte(lecteur.session().execute_cypher(q)));
            assert_eq!(lues, avant, "{ou}, relation {k}, lecteur");
            drop(lecteur);
            // Qui la rétablit vient de s'ouvrir, puis tient la base depuis le début.
            let mut neuf = Pair::ouvrir(&base);
            for pair in [&mut neuf, &mut temoin] {
                assert_eq!(vues.map(|q| pair.joue(q)), avant, "{ou}, relation {k}");
            }
            neuf.finir();
            temoin.finir();
            let db = ObrainDB::open(&base).unwrap();
            let rouverte = vues.map(|q| texte(db.session().execute_cypher(q)));
            assert_eq!(rouverte, avant, "{ou}, relation {k}, rouverte");
            db.close().unwrap();
        }
    }
}

/// Qui découvre ce qu'un mort a laissé.
#[derive(Clone, Copy, PartialEq)]
enum Reprise {
    /// Un écrivain qui s'ouvre après lui, exclusif.
    Exclusive,
    /// Un écrivain qui s'ouvre après lui, partagé.
    Partagee,
    /// Un écrivain partagé qui était là, et un lecteur aussi.
    Vivante,
}

/// Joue `invariants` et l'index, et rend ce qu'il y a de vrai pour les billets `x` et `y`.
fn entier(joue: &mut dyn FnMut(&str) -> String, (x, y): (u64, u64), ou: &str) -> String {
    for (requete, voulu) in invariants() {
        assert_eq!(joue(requete), voulu, "{ou} : {requete}");
    }
    joue(&format!(
        "MATCH (b:Billet) WHERE b.cle IN [{x}, {y}] \
         OPTIONAL MATCH ()-[r]->(b) WITH b, min(left(type(r), 4)) AS type \
         OPTIONAL MATCH (c:Compte)-[:TIENT]->(b) \
         RETURN c.n, CASE b.cle WHEN {x} THEN 'x' ELSE 'y' END, CASE WHEN b:Vu THEN 1 ELSE 0 END, \
                size(labels(b)), size(keys(b)), type ORDER BY b.cle"
    ))
}

/// Mort à chaque pas de l'écriture, l'un après l'autre : une transaction est entière ou n'est pas,
/// et tous sont d'accord là-dessus.
fn mourir_a_chaque_pas(partage: bool, reprise: Reprise) {
    // Le billet {x} est tenu par le compte 0 ; {y} n'existe pas.
    let creer = "CREATE (:Billet {cle: {y}, long: '{long}'}) \
                 | MATCH (b:Billet {cle: {y}}), (c:Compte {n: 1}) CREATE (c)-[:TIENT]->(b)";
    let detruire = "MATCH (b:Billet {cle: {x}}) DETACH DELETE b";
    let deplacer = "MATCH (:Compte)-[t:TIENT]->(b:Billet {cle: {x}}) DELETE t \
                    | MATCH (b:Billet {cle: {x}}), (c:Compte {n: 2}) CREATE (c)-[:TIENT]->(b)";
    let changer = "MATCH (b:Billet {cle: {x}}) SET b.cle = {y}, b:Vu";
    let virer = "MATCH (c:Compte {n: 3}) SET c.solde = c.solde - 7 \
                 | MATCH (c:Compte {n: 4}) SET c.solde = c.solde + 7";
    // Une étiquette, une clé et un type que personne n'a encore nommés.
    let nommer = "MATCH (b:Billet {cle: {x}}) SET b:Neuf{n}, b.neuve{n} = 1 \
                  | MATCH (b:Billet {cle: {x}}), (c:Compte {n: 5}) CREATE (c)-[:NEUF{n} {neuf{n}: 1}]->(b)";
    let (avant, rien) = ("0,x,0,1,2,TIEN", "");
    let ordres = [
        ("deux", creer, "0,x,0,1,2,TIEN;1,y,0,1,2,TIEN"),
        ("defaire", creer, avant),
        ("deux", detruire, rien),
        ("defaire", detruire, avant),
        ("deux", deplacer, "2,x,0,1,2,TIEN"),
        ("defaire", deplacer, avant),
        ("deux", changer, "0,y,1,2,2,TIEN"),
        ("defaire", changer, avant),
        ("deux", virer, avant),
        ("defaire", virer, avant),
        ("deux", nommer, "0,x,0,2,3,NEUF"),
        ("defaire", nommer, avant),
        ("checkpoint", "", avant),
    ];
    let long = "x".repeat(300);
    let seul = nombre("OBRAIN_TEST_ORDRE", u64::MAX);
    for (o, (verbe, corps, apres)) in ordres.into_iter().enumerate() {
        if seul != u64::MAX && seul != o as u64 {
            continue;
        }
        let dossier = tempfile::tempdir().unwrap();
        let (seuil, base) = depart(&dossier, nombre("OBRAIN_TEST_GRAINE", 1));
        let ouvrir = |partage: bool| {
            if partage {
                Pair::ouvrir_avec(&base, seuil)
            } else {
                Pair::exclusif(&base, seuil)
            }
        };
        let mut la = (reprise == Reprise::Vivante).then(|| {
            let temoin = ouvrir(true);
            (temoin, ObrainDB::open_read_only(&base).unwrap())
        });
        // Ce qu'on a lu après la dernière mort.
        let mut laisse: Option<((u64, u64), String)> = None;
        for n in 1.. {
            let ou = format!("ordre {o} ({verbe}), pas {n}");
            let mut pair = ouvrir(partage);
            if let Some((cles, lu)) = laisse.take() {
                let repris = entier(&mut |q| pair.joue(q), cles, &format!("{ou}, repris"));
                assert_eq!(repris, lu, "{ou}, repris");
                assert_eq!(pair.dire("index"), "d'accord", "{ou}, repris");
            }
            let (x, y) = (n * 2 % 150, n * 2 % 150 + 1);
            pair.joue(&format!(
                "MATCH (b:Billet) WHERE b.cle IN [{x}, {y}] DETACH DELETE b"
            ));
            pair.joue(&format!(
                "MATCH (c:Compte {{n: 0}}) CREATE (c)-[:TIENT]->(:Billet {{cle: {x}, long: '{long}'}})"
            ));
            pair.dire(&format!("pas {n}"));
            let ordre = (corps.replace("{x}", &x.to_string()))
                .replace("{y}", &y.to_string())
                .replace("{n}", &n.to_string())
                .replace("{long}", &long);
            let vit = pair.survit(format!("{verbe} {ordre}").trim());
            if vit {
                pair.dire("pas 0");
                pair.finir();
            }
            let voulus = if vit { &[apres][..] } else { &[avant, apres] };
            let lire = |db: &ObrainDB, qui: &str| {
                let ou = format!("{ou}, {qui}");
                let mut joue = |q: &str| texte(db.session().execute_cypher(q));
                let lu = entier(&mut joue, (x, y), &ou);
                assert_eq!(par_l_index(db), "d'accord", "{ou}");
                assert!(voulus.contains(&lu.as_str()), "{ou} : {lu}");
                lu
            };
            let mut lu = lire(&ObrainDB::open_read_only(&base).unwrap(), "lecteur neuf");
            if let Some((temoin, fidele)) = &mut la {
                assert_eq!(lire(fidele, "lecteur fidèle"), lu, "{ou}");
                let vu = entier(&mut |q| temoin.joue(q), (x, y), &format!("{ou}, témoin"));
                assert_eq!(vu, lu, "{ou}, témoin");
                assert_eq!(temoin.dire("index"), "d'accord", "{ou}, témoin");
                // Le mort ne tient plus rien.
                temoin.joue("MATCH (c:Compte) SET c.solde = c.solde");
                temoin.joue(&format!(
                    "MATCH (b:Billet) WHERE b.cle IN [{x}, {y}] SET b.cle = b.cle"
                ));
                // Validée sans avoir été annoncée, sa transaction l'est par qui écrit après lui.
                lu = lire(fidele, "lecteur fidèle, après une écriture");
            } else if partage != (reprise == Reprise::Partagee) {
                let mut autre = ouvrir(!partage);
                let vu = entier(&mut |q| autre.joue(q), (x, y), &format!("{ou}, reprise"));
                assert_eq!(vu, lu, "{ou}, reprise");
                assert_eq!(autre.dire("index"), "d'accord", "{ou}, reprise");
                autre.finir();
            }
            if vit {
                eprintln!("{verbe} {corps} : {n} pas");
                break;
            }
            laisse = Some(((x, y), lu));
        }
        if let Some((temoin, fidele)) = la {
            drop(fidele);
            temoin.finir();
        }
    }
}

#[test]
fn un_exclusif_mort_a_chaque_pas_repris_par_un_exclusif() {
    mourir_a_chaque_pas(false, Reprise::Exclusive);
}

#[test]
fn un_exclusif_mort_a_chaque_pas_repris_par_un_partage() {
    mourir_a_chaque_pas(false, Reprise::Partagee);
}

#[test]
fn un_partage_mort_a_chaque_pas_repris_par_un_exclusif() {
    mourir_a_chaque_pas(true, Reprise::Exclusive);
}

#[test]
fn un_partage_mort_a_chaque_pas_repris_par_un_partage() {
    mourir_a_chaque_pas(true, Reprise::Partagee);
}

#[test]
fn un_partage_mort_a_chaque_pas_devant_un_autre() {
    mourir_a_chaque_pas(true, Reprise::Vivante);
}

/// Copie une base que personne ne tient.
fn copier(de: &Path, vers: &Path) {
    let _ = std::fs::remove_dir_all(vers);
    std::fs::create_dir(vers).unwrap();
    for f in std::fs::read_dir(de).unwrap().map(Result::unwrap) {
        if f.file_type().unwrap().is_file() {
            // Les tables partagées sont surtout des trous : on ne copie pas ses zéros.
            let octets = std::fs::read(f.path()).unwrap();
            let pleins = octets.iter().rposition(|o| *o != 0).map_or(0, |i| i + 1);
            let mut copie = std::fs::File::create(vers.join(f.file_name())).unwrap();
            copie.write_all(&octets[..pleins]).unwrap();
            copie.set_len(octets.len() as u64).unwrap();
        }
    }
}

/// Ce que porte une base : tout, sauf les identifiants.
fn portee(joue: &mut dyn FnMut(&str) -> String) -> [String; 4] {
    [
        "MATCH (n) RETURN count(n), sum(size(labels(n))), sum(size(keys(n)))",
        "MATCH ()-[r]->() RETURN type(r), count(r) ORDER BY type(r)",
        "MATCH (b:Billet) OPTIONAL MATCH (c:Compte)-[r]->(b) \
         RETURN b.cle, c.n, type(r), size(labels(b)) ORDER BY b.cle, c.n, type(r)",
        "MATCH (c:Compte) RETURN c.n, c.solde, size(labels(c)) ORDER BY c.n",
    ]
    .map(joue)
}

const BILLETS: &str = "MATCH (c:Compte) CREATE (c)-[:TIENT]->(:Billet {cle: c.n, long: 'long'})";

/// Un mort laisse une transaction ouverte ; qui la défait meurt aussi, à chaque pas de son
/// ouverture et de sa fermeture.
#[test]
fn mourir_en_reprenant_ne_laisse_rien_a_moitie() {
    let ouverte = [
        "MATCH (b:Billet {cle: 1}) DETACH DELETE b",
        "MATCH (:Compte)-[t:TIENT]->(b:Billet {cle: 2}) DELETE t",
        "MATCH (b:Billet {cle: 2}), (c:Compte {n: 7}) CREATE (c)-[:NEUF {k: 1}]->(b)",
        "MATCH (b:Billet {cle: 3}) SET b.cle = 30, b:Vu, b.neuve = 1",
        "MATCH (c:Compte {n: 4}) SET c.solde = 0",
        "MATCH (c:Compte {n: 5}) CREATE (c)-[:TIENT]->(:Billet {cle: 50, long: 'long'})",
    ];
    for (mort_partage, partage) in [(false, false), (false, true), (true, false), (true, true)] {
        let dossier = tempfile::tempdir().unwrap();
        let (_, laissee) = depart(&dossier, nombre("OBRAIN_TEST_GRAINE", 2));
        let mut mort = if mort_partage {
            Pair::ouvrir(&laissee)
        } else {
            Pair::exclusif(&laissee, SEUIL_ORDINAIRE)
        };
        mort.joue(BILLETS);
        let avant = portee(&mut |q| mort.joue(q));
        assert_eq!(mort.dire("commencer"), "");
        for q in ouverte {
            let r = mort.dire(&format!("tenue {q}"));
            assert!(!r.starts_with('!'), "{q} : {r}");
        }
        mort.tuer();
        let base = dossier.path().join("copie");
        for n in (1..).step_by(nombre("OBRAIN_TEST_UN_PAS_SUR", 7) as usize) {
            let ou = format!("mort partagé {mort_partage}, repris partagé {partage}, pas {n}");
            copier(&laissee, &base);
            let mort = Pair::meurt_au_pas(partage, &base, n);
            let lecteur = ObrainDB::open_read_only(&base).unwrap();
            let lu = portee(&mut |q| texte(lecteur.session().execute_cypher(q)));
            assert_eq!(lu, avant, "{ou}, lecteur");
            drop(lecteur);
            // L'un ou l'autre : chacun suit la moitié des morts.
            let mut suivant = if n % 2 == 0 {
                Pair::ouvrir(&base)
            } else {
                Pair::exclusif(&base, SEUIL_ORDINAIRE)
            };
            assert_eq!(portee(&mut |q| suivant.joue(q)), avant, "{ou}, suivant");
            assert_eq!(suivant.dire("index"), "d'accord", "{ou}, suivant");
            suivant.finir();
            if !mort {
                eprintln!("{ou} : fini");
                break;
            }
        }
    }
}

/// Un écrivain meurt en s'ouvrant ou en se fermant, à chaque pas, pendant que d'autres
/// travaillent : ils ne s'en aperçoivent pas.
/// Récrire une propriété finit par remplir l'unité qui la porte, et la fait récrire en place sans
/// ce qui y était remplacé. Mort à chaque pas de cela, aucune valeur ne manque.
#[test]
fn mourir_en_tassant_une_chaine_ne_perd_aucune_valeur() {
    let dossier = tempfile::tempdir().unwrap();
    // `v` vient avant celles qu'on ne récrira pas, et tient moins de place : elles se décalent
    // de moins que leur longueur, et une récriture coupée les abîmerait.
    let depart = base(
        &dossier,
        &["CREATE (:T {v: true, a: 1, b: 'deux', c: 3.5, m: 0})\
           -[:R {v: true, a: 4, m: 0}]->(:T2)"],
    );
    let copie = dossier.path().join("copie");
    for n in 1.. {
        // Toujours la même suite d'écritures : chacun de ses pas est vu.
        let _ = std::fs::remove_dir_all(&copie);
        copier(&depart, &copie);
        let mut pair = Pair::exclusif(&copie, SEUIL_ORDINAIRE);
        // Le journal porte entière une unité qu'il voit pour la première fois. Il l'a vue, et on
        // le coupe : de ce qui y est déjà, il n'a plus rien.
        for _ in 0..3 {
            pair.joue("MATCH (t:T)-[r:R]->() SET t.m = 0, r.m = 0");
        }
        assert_eq!(pair.dire("checkpoint"), "");
        pair.dire(&format!("pas {n}"));
        // Assez pour remplir l'unité du nœud, et celle de la relation. Tantôt l'une, tantôt
        // l'autre : celle que la transaction n'écrit pas, rien d'autre ne la rendrait. Dans cet
        // ordre, l'unité du nœud se remplit sur `v`, et coupée ses entrées ne se lisent plus.
        let mort = (1..=16).find(|i| {
            let ecrire = if i % 3 == 2 {
                format!("SET t.v = {0}, r.v = {0}", i % 2 == 0)
            } else {
                format!("SET t.m = {i}, r.m = {i}")
            };
            !pair.survit(&format!("deux MATCH (t:T)-[r:R]->() {ecrire}"))
        });
        if mort.is_none() {
            pair.dire("pas 0");
            pair.finir();
        }
        let requete = "MATCH (t:T)-[r:R]->() \
                       RETURN t.a, t.b, t.c, r.a, size(keys(t)), size(keys(r)), t.v, t.m, r.v, r.m";
        let lue = texte(
            ObrainDB::open_read_only(&copie)
                .unwrap()
                .session()
                .execute_cypher(requete),
        );
        let apres = |i: u64| {
            let v = i < 2 || ((i - 2) / 3).is_multiple_of(2);
            let m = if i % 3 == 2 { i - 1 } else { i };
            format!("1,deux,Float64(3.5),4,5,3,Bool({v}),{m},Bool({v}),{m}")
        };
        // Celle dont il est mort a pu être validée.
        let voulues = mort.map_or(vec![apres(16)], |i| vec![apres(i - 1), apres(i)]);
        assert!(
            voulues.contains(&lue),
            "pas {n} : {lue} au lieu de {voulues:?}"
        );
        let mut reprise = Pair::exclusif(&copie, SEUIL_ORDINAIRE);
        assert_eq!(reprise.joue(requete), lue, "pas {n}, reprise");
        reprise.finir();
        if mort.is_none() {
            eprintln!("{n} pas");
            break;
        }
    }
}

#[test]
fn mourir_en_s_ouvrant_ne_gene_pas_les_autres() {
    let dossier = tempfile::tempdir().unwrap();
    let (_, base) = depart(&dossier, nombre("OBRAIN_TEST_GRAINE", 1));
    let mut temoin = Pair::ouvrir(&base);
    temoin.joue(BILLETS);
    let fidele = ObrainDB::open_read_only(&base).unwrap();
    for n in 1.. {
        let mort = Pair::meurt_au_pas(true, &base, n);
        let ou = format!("pas {n}");
        temoin.joue(&format!(
            "MATCH (c:Compte {{n: {}}}) SET c.solde = c.solde + 1, c:Neuf{n}",
            n % 24
        ));
        let voulu = portee(&mut |q| temoin.joue(q));
        assert_eq!(temoin.dire("index"), "d'accord", "{ou}, témoin");
        let neuf = ObrainDB::open_read_only(&base).unwrap();
        for (db, qui) in [(&fidele, "fidèle"), (&neuf, "neuf")] {
            let lu = portee(&mut |q| texte(db.session().execute_cypher(q)));
            assert_eq!(lu, voulu, "{ou}, lecteur {qui}");
        }
        if !mort {
            eprintln!("{ou} : fini");
            break;
        }
    }
    drop(fidele);
    temoin.finir();
}

/// Le courant coupé : les zones n'ont rien reçu de ce que le WAL porte. Un lecteur qui s'ouvre
/// avant tout écrivain le sert quand même, et n'écrit rien.
#[test]
fn un_lecteur_sert_ce_que_seul_le_wal_porte() {
    for partage in [false, true] {
        let dossier = tempfile::tempdir().unwrap();
        let (_, base) = depart(&dossier, 2);
        let avant = dossier.path().join("avant");
        copier(&base, &avant);
        let mut pair = if partage {
            Pair::ouvrir(&base)
        } else {
            Pair::exclusif(&base, SEUIL_ORDINAIRE)
        };
        for q in [
            BILLETS,
            "MATCH (b:Billet {cle: 1}) DETACH DELETE b",
            "MATCH (b:Billet {cle: 3}) SET b.cle = 30, b:Vu, b.neuve = 1",
            "MATCH (c:Compte {n: 4}), (b:Billet {cle: 6}) CREATE (c)-[:NEUF]->(b)",
        ] {
            pair.joue(q);
        }
        let voulu = portee(&mut |q| pair.joue(q));
        pair.tuer();
        for registre in [true, false] {
            let coupee = dossier.path().join("coupee");
            copier(&avant, &coupee);
            for f in ["substrate.wal", "substrate.wal.lsn", "substrate.wal.reg"] {
                if base.join(f).exists() && (registre || f != "substrate.wal.reg") {
                    std::fs::copy(base.join(f), coupee.join(f)).unwrap();
                }
            }
            let ou = format!("partagé {partage}, registre {registre}");
            let lecteur = ObrainDB::open_read_only(&coupee).unwrap();
            for fois in 0..2 {
                let lu = portee(&mut |q| texte(lecteur.session().execute_cypher(q)));
                assert_eq!(lu, voulu, "{ou}, lecture {fois}");
            }
            drop(lecteur);
            let db = ObrainDB::open(&coupee).unwrap();
            let repris = portee(&mut |q| texte(db.session().execute_cypher(q)));
            assert_eq!(repris, voulu, "{ou}, repris");
            db.close().unwrap();
        }
    }
}

/// Chacun compte les degrés pour soi : ce qu'un autre écrit, ou supprime, n'y laisse rien de faux.
#[test]
fn les_degres_disent_les_relations() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(&dossier, &["UNWIND range(0, 5) AS i CREATE (:D {n: i})"]);
    let (mut a, mut b) = (Pair::ouvrir(&base), Pair::ouvrir(&base));
    let creer = |i: u32| {
        format!(
            "MATCH (x:D {{n: {i}}}), (y:D {{n: {}}}) CREATE (x)-[:R]->(y)",
            i + 1
        )
    };
    a.joue(&creer(0));
    a.joue(&creer(2));
    b.joue(&creer(4));
    a.joue("MATCH (:D {n: 2})-[r:R]->() DELETE r");
    let requetes = [
        "MATCH (d:D) WHERE (d)-[:R]->() RETURN count(d), sum(d.n)",
        "MATCH (d:D) WHERE NOT ()-[:R]->(d) RETURN count(d), sum(d.n)",
        "MATCH (d:D) RETURN sum(COUNT { (d)-[:R]-() })",
    ];
    let voulues = ["2,4", "4,9", "4"];
    for pair in [&mut a, &mut b] {
        assert_eq!(requetes.map(|q| pair.joue(q)), voulues);
    }
    let lire = |db: &ObrainDB| requetes.map(|q| texte(db.session().execute_cypher(q)));
    assert_eq!(lire(&ObrainDB::open_read_only(&base).unwrap()), voulues);
    a.finir();
    b.finir();
    assert_eq!(lire(&ObrainDB::open_read_only(&base).unwrap()), voulues);
    for _ in 0..2 {
        let db = ObrainDB::open(&base).unwrap();
        assert_eq!(lire(&db), voulues);
        db.close().unwrap();
    }
}

#[test]
fn une_relation_ne_survit_pas_a_son_noeud() {
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &[
            "UNWIND range(0, 399) AS i CREATE (:D {k: i})",
            "CREATE (:P {k: 0})",
        ],
    );
    let mut pairs: Vec<Pair> = (0..2).map(|_| Pair::ouvrir(&base)).collect();
    let faits = ensemble(&mut pairs, |i| {
        if i == 0 {
            "chaque 0 400 MATCH (n:D {k: {i}}) DETACH DELETE n".into()
        } else {
            "chaque 0 400 MATCH (n:D {k: {i}}), (p:P) CREATE (p)-[:R {k: {i}}]->(n)".into()
        }
    });
    for pair in &mut pairs {
        let vus = pair.joue("MATCH (n:D) RETURN count(n)");
        let liens = pair.joue("MATCH ()-[r:R]->() RETURN count(r)");
        let depuis = pair.joue("MATCH (:P)-[r:R]->(n) RETURN count(n)");
        assert_eq!((&*vus, &*liens, &*depuis), ("0", "0", "0"), "{faits:?}");
    }
    pairs.into_iter().for_each(Pair::finir);
    let db = ObrainDB::open(&base).unwrap();
    let dites = |q: &str| texte(db.session().execute_cypher(q));
    for i in 1..3000 {
        let trouvee = db.get_edge(obrain_common::types::EdgeId(i));
        assert!(trouvee.is_none(), "{trouvee:?}");
    }
    assert_eq!(
        dites("MATCH ()-[r]->() RETURN count(r)"),
        "0",
        "{faits:?} {} / {}",
        dites("MATCH (a)-[r]->(b) RETURN id(r), r.k, id(a), id(b)"),
        dites("MATCH ()-[r:R]->() RETURN id(r), r.k"),
    );
    db.close().unwrap();
}
