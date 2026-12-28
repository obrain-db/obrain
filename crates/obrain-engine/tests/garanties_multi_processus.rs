//! Ce que l'écriture partagée garantit à plusieurs processus ouverts EN MÊME TEMPS.
//!
//! Chaque écrivain est un vrai processus, tenu ouvert et commandé ligne à ligne : c'est ce qu'un
//! pair a en mémoire (contraintes, types, index) qui est éprouvé, pas ce qu'il relit en s'ouvrant.
#![cfg(feature = "cypher")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use obrain_common::types::Value;
use obrain_engine::ObrainDB;

const BASE: &str = "OBRAIN_TEST_GARANTIES_BASE";

/// Un écrivain partagé dans son processus.
struct Pair {
    processus: Child,
    vers: ChildStdin,
    depuis: BufReader<ChildStdout>,
}

impl Pair {
    fn ouvrir(base: &Path) -> Self {
        let mut processus = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "un_pair", "--nocapture"])
            .env(BASE, base)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut pair = Self {
            vers: processus.stdin.take().unwrap(),
            depuis: BufReader::new(processus.stdout.take().unwrap()),
            processus,
        };
        assert_eq!(pair.lire(), "prêt");
        pair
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
    let db = ObrainDB::open_shared_write(base).unwrap();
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
            "checkpoint" => vide(db.wal_checkpoint()),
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
            // `chaque DE A requête` : `{i}` prend chaque valeur ; rend le nombre de réussites.
            "chaque" => {
                let mut mots = reste.splitn(3, ' ');
                let de: usize = mots.next().unwrap().parse().unwrap();
                let a: usize = mots.next().unwrap().parse().unwrap();
                let requete = mots.next().unwrap();
                let faits = (de..a)
                    .filter(|i| {
                        let q = requete.replace("{i}", &i.to_string());
                        db.session().execute_cypher(&q).is_ok()
                    })
                    .count();
                faits.to_string()
            }
            "banque" => {
                let mut mots = reste.split(' ').map(|m| m.parse::<u64>().unwrap());
                banque(&db, mots.next().unwrap(), mots.next().unwrap())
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
        let genre = match std::env::var("GENRES") {
            Ok(g) => { let v: Vec<u64> = g.split(',').map(|x| x.parse().unwrap()).collect(); v[hasard(v.len() as u64) as usize] }
            _ => hasard(100),
        };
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
fn invariants() -> [(&'static str, String); 6] {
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

#[test]
fn au_hasard_avec_des_morts() {
    let graine: u64 = std::env::var("OBRAIN_TEST_GRAINE").map_or(7, |g| g.parse().unwrap());
    let manches: u64 = std::env::var("OBRAIN_TEST_MANCHES").map_or(6, |g| g.parse().unwrap());
    let dossier = tempfile::tempdir().unwrap();
    let base = base(
        &dossier,
        &[
            "CREATE CONSTRAINT b FOR (n:Billet) REQUIRE n.cle IS UNIQUE",
            &format!(
                "UNWIND range(0, {}) AS i CREATE (:Compte {{n: i, solde: {SOLDE}}})",
                COMPTES - 1
            ),
        ],
    );
    let mut pairs: Vec<Pair> = (0..PAIRS).map(|_| Pair::ouvrir(&base)).collect();
    for m in 0..manches {
        for (i, pair) in pairs.iter_mut().enumerate() {
            pair.envoyer(&format!("banque {} {}", graine * 1000 + m * 10 + i as u64, std::env::var("TOURS").unwrap_or("250".into())));
        }
        // L'un d'eux meurt au milieu ; un autre prend sa place pendant que le reste écrit.
        std::thread::sleep(std::time::Duration::from_millis(
            20 + (graine * 37 + m * 61) % 200,
        ));
        if std::env::var("SANS_MORT").is_ok() { pairs.push(Pair::ouvrir(&base)); pairs.pop().unwrap().finir(); let faits: Vec<String> = pairs.iter_mut().map(Pair::lire).collect(); eprintln!("{faits:?}"); let garder = || { let _ = std::process::Command::new("cp").args(["-r", base.to_str().unwrap(), &format!("/tmp/sonde/base_{graine}")]).status(); }; for (requete, voulu) in invariants() { let lu = pairs[0].joue(requete); if lu != voulu { garder(); } assert_eq!(lu, voulu, "sans mort {m} {requete}"); } let t: Vec<_> = pairs.iter_mut().map(|p| TOTAUX.map(|q| p.joue(q))).collect(); if !t.windows(2).all(|x| x[0] == x[1]) { garder(); } assert!(t.windows(2).all(|x| x[0] == x[1]), "sans mort {m} : {t:?}"); continue; }
        pairs.remove(m as usize % PAIRS).tuer();
        pairs.push(Pair::ouvrir(&base));
        let faits: Vec<String> = pairs[..PAIRS - 1].iter_mut().map(Pair::lire).collect();
        let mut totaux = Vec::new();
        for (i, pair) in pairs.iter_mut().enumerate() {
            for (requete, voulu) in invariants() {
                let lu = pair.joue(requete);
                if lu != voulu {
                    eprintln!("DIAG {requete} : {lu} pas {voulu}");
                    let vers = format!("/tmp/sonde/base_{graine}");
                    let _ = std::process::Command::new("cp").args(["-r", base.to_str().unwrap(), &vers]).status();
                    for _ in 0..2 {
                        for q in [requete, "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) RETURN id(b), b.cle", "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) MATCH (x)-[r]->(b) RETURN id(b), id(r), type(r), id(x), labels(x)", "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) MATCH (x)-[r]->(y) WHERE id(y) = id(b) RETURN id(b), id(r), type(r), id(x), labels(x)"] {
                            eprintln!("DIAG {}", pair.joue(q));
                        }
                        let l = ObrainDB::open_read_only(&base).unwrap();
                        for q in [requete, "MATCH (b:Billet) WHERE NOT (:Compte)-[:TIENT]->(b) RETURN id(b), b.cle"] {
                            eprintln!("DIAG lecteur {}", texte(l.session().execute_cypher(q)));
                        }
                        std::thread::sleep(std::time::Duration::from_millis(500));
                    }
                }
                assert_eq!(
                    pair.joue(requete),
                    voulu,
                    "manche {m}, pair {i} : {requete} {faits:?}"
                );
            }
            totaux.push(TOTAUX.map(|q| pair.joue(q)));
            // Par l'index, chacun se retrouve.
            for (n, c) in [("Billet", "cle"), ("Jour", "n")] {
                let tous = pair.joue(&format!("MATCH (b:{n}) RETURN collect({{k: b.{c}, i: id(b)}})"));
                let _ = &tous;
                let combien: usize = pair.joue(&format!("MATCH (b:{n}) RETURN count(b)")).parse().unwrap();
                let mut vus = 0;
                let cles: Vec<u64> = if n == "Jour" { (0..10).collect() } else { (0..150).chain(1000..1150).collect() };
                for k in cles {
                    vus += pair.joue(&format!("MATCH (b:{n} {{{c}: {k}}}) RETURN count(b)")).parse::<usize>().unwrap();
                }
                if vus != combien { eprintln!("INDEX manche {m} pair {i} {n} : {vus} par l'index, {combien} en tout"); let vers = format!("/tmp/sonde/base_{graine}"); let _ = std::process::Command::new("cp").args(["-r", base.to_str().unwrap(), &vers]).status(); }
                assert_eq!(vus, combien, "manche {m}, pair {i}, index {n}");
            }
        }
        if !totaux.windows(2).all(|t| t[0] == t[1]) {
            let vers = format!("/tmp/sonde/base_{graine}");
            let _ = std::process::Command::new("cp").args(["-r", base.to_str().unwrap(), &vers]).status();
            for tour in 0..2 {
                for (i, pair) in pairs.iter_mut().enumerate() {
                    for q in [TOTAUX[0], TOTAUX[1], "MATCH (b:Billet) RETURN count(b)", "MATCH (a)-[r:TIENT]->(b) RETURN count(r)", "MATCH (a:Compte)-[r:TIENT]->(b:Billet) RETURN count(r)", "MATCH ()-[r:TIENT]->() RETURN sum(id(r))", "MATCH ()-[r:TIENT]->() RETURN collect(id(r))"] {
                        eprintln!("DIAG tour {tour} pair {i} {q} : {}", pair.joue(q));
                    }
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
        }
        assert!(
            totaux.windows(2).all(|t| t[0] == t[1]),
            "manche {m} : {totaux:?}"
        );
        let lecteur = ObrainDB::open_read_only(&base).unwrap();
        assert_eq!(
            TOTAUX.map(|q| texte(lecteur.session().execute_cypher(q))),
            totaux[0],
            "lecteur, manche {m}"
        );
    }
    let totaux = TOTAUX.map(|q| pairs[0].joue(q));
    let soldes = pairs[0].joue("MATCH (c:Compte) RETURN c.n, c.solde ORDER BY c.n");
    pairs.into_iter().for_each(Pair::finir);
    let vers = format!("/tmp/sonde/base_{graine}");
    let _ = std::process::Command::new("cp").args(["-r", base.to_str().unwrap(), &vers]).status();
    let db = ObrainDB::open(&base).unwrap();
    let apres = texte(db.session().execute_cypher("MATCH (c:Compte) RETURN c.n, c.solde ORDER BY c.n"));
    if apres != soldes { eprintln!("SOLDES avant {soldes}\nSOLDES apres {apres}"); } else { let _ = std::fs::remove_dir_all(&vers); }
    for (requete, voulu) in invariants() {
        assert_eq!(
            texte(db.session().execute_cypher(requete)),
            voulu,
            "rouverte : {requete}"
        );
    }
    assert_eq!(
        TOTAUX.map(|q| texte(db.session().execute_cypher(q))),
        totaux,
        "rouverte"
    );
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
    eprintln!("doublon {doublon}\ncontraintes {vues}\nnul {nul}");
    a.joue("DROP CONSTRAINT v");
    let apres = b.dire("seule CREATE (:V {k: 1})");
    eprintln!("après DROP {apres}");
    assert!(doublon.starts_with('!') && nul.starts_with('!') && !apres.starts_with('!'));
    a.finir();
    b.finir();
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
        if let Some(e) = db.get_edge(obrain_common::types::EdgeId(i)) {
            eprintln!(
                "VIVE {e:?} src {:?} dst {:?}",
                db.get_node(e.src).is_some(),
                db.get_node(e.dst).is_some()
            );
        }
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
