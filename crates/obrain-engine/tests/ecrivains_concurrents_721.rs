//! (obrain#721, obrain#334) Quatre processus écrivent les mêmes nœuds en écriture partagée.
//!
//! Aucune mise à jour validée ne se perd : un compteur et une liste finissent au total exact, que
//! l'incrément tienne en une requête, qui se rejoue d'elle-même, ou en une transaction que son
//! auteur rejoue sur conflit. Et tous convergent : quand ils se taisent, chacun lit la même chose,
//! sans rouvrir, qu'un lecteur et que la base rouverte.
#![cfg(feature = "cypher")]

use std::io::{BufRead as _, BufReader, Write as _};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use obrain_common::types::Value;
use obrain_common::utils::error::{Error, Result, TransactionError};
use obrain_engine::ObrainDB;

const ROLE: &str = "OBRAIN_TEST_721";
const ECRIVAINS: usize = 4;

/// Ce test, relancé dans un autre processus.
struct Enfant {
    processus: Child,
    vers: ChildStdin,
    depuis: BufReader<ChildStdout>,
}

impl Enfant {
    fn lancer(test: &str, role: &str) -> Self {
        let mut processus = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env(ROLE, role)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut enfant = Self {
            vers: processus.stdin.take().unwrap(),
            depuis: BufReader::new(processus.stdout.take().unwrap()),
            processus,
        };
        enfant.attendre("PRET");
        enfant
    }

    fn dire(&mut self, mot: &str) {
        writeln!(self.vers, "{mot}").unwrap();
    }

    /// Ce qui suit `mot` sur la première ligne qui le porte.
    fn attendre(&mut self, mot: &str) -> String {
        loop {
            let mut ligne = String::new();
            assert_ne!(self.depuis.read_line(&mut ligne).unwrap(), 0, "enfant mort");
            if let Some((_, suite)) = ligne.split_once(mot) {
                return suite.trim().to_string();
            }
        }
    }

    fn finir(mut self) {
        self.dire("fin");
        assert!(self.processus.wait().unwrap().success());
    }
}

/// Côté enfant : `None` quand le parent en a fini.
fn ordre() -> Option<String> {
    let mut ligne = String::new();
    std::io::stdin().read_line(&mut ligne).unwrap();
    Some(ligne.trim().to_string()).filter(|mot| mot != "fin")
}

fn repondre(mot: &str) {
    println!("{mot}");
    std::io::stdout().flush().unwrap();
}

fn conflit<T>(r: &Result<T>) -> bool {
    matches!(
        r,
        Err(Error::Transaction(TransactionError::WriteConflict(_)))
    )
}

fn lire_puis_ecrire(db: &ObrainDB) -> Result<()> {
    let mut session = db.session();
    session.begin_transaction()?;
    let ecrit = (session.execute_cypher("MATCH (n:C) RETURN n.c")).and_then(|r| {
        let Value::Int64(c) = r.rows[0][0] else {
            panic!("{:?}", r.rows)
        };
        session.execute_cypher(&format!("MATCH (n:C) SET n.c = {}", c + 1))
    });
    match ecrit {
        Ok(_) => session.commit(),
        Err(e) => {
            session.rollback()?;
            Err(e)
        }
    }
}

#[test]
fn aucun_increment_valide_ne_se_perd() {
    const PAR_ECRIVAIN: usize = 100;
    if let Ok(base) = std::env::var(ROLE) {
        let db = ObrainDB::open_shared_write(base).unwrap();
        repondre("PRET");
        while let Some(mode) = ordre() {
            let mut faits = 0;
            while faits < PAR_ECRIVAIN {
                let seule = |requete| db.session().execute_cypher(requete).map(|_| ());
                let r = match mode.as_str() {
                    "requete" => seule("MATCH (n:C) SET n.c = n.c + 1"),
                    "liste" => seule("MATCH (n:C) SET n.l = n.l + [1]"),
                    _ => lire_puis_ecrire(&db),
                };
                if !conflit(&r) {
                    r.unwrap();
                    faits += 1;
                }
            }
            repondre("FAIT");
        }
        return;
    }
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    {
        let db = ObrainDB::open(&base).unwrap();
        (db.session().execute_cypher("CREATE (:C {c: 0, l: []})")).unwrap();
        db.close().unwrap();
    }
    let mut enfants: Vec<Enfant> = (0..ECRIVAINS)
        .map(|_| Enfant::lancer("aucun_increment_valide_ne_se_perd", base.to_str().unwrap()))
        .collect();
    let total = (ECRIVAINS * PAR_ECRIVAIN) as i64;
    for (mode, c, l) in [
        ("requete", total, 0),
        ("liste", total, total),
        ("transaction", 2 * total, total),
    ] {
        for e in &mut enfants {
            e.dire(mode);
        }
        for e in &mut enfants {
            e.attendre("FAIT");
        }
        let db = ObrainDB::open_read_only(&base).unwrap();
        let r = db.session().execute("MATCH (n:C) RETURN n.c, size(n.l)");
        assert_eq!(
            r.unwrap().rows,
            [[Value::Int64(c), Value::Int64(l)]],
            "{mode}"
        );
    }
    enfants.into_iter().for_each(Enfant::finir);
}

const NOEUDS: u64 = 3;

fn etat(db: &ObrainDB) -> String {
    let r = db.session().execute_cypher(
        "MATCH (n:P) RETURN n.i, n.a, n.b, n.texte, n.vecteur, n.melange, labels(n) ORDER BY n.i",
    );
    format!("{:?}", r.unwrap().rows)
}

/// Des écritures de toute nature, seules, en transaction, annulées ou hors transaction.
fn ecrire_au_hasard(db: &ObrainDB, moi: u64) {
    let mut graine = 0x9E37_79B9 + moi;
    let mut tirer = |borne: u64| {
        graine ^= graine << 13;
        graine ^= graine >> 7;
        graine ^= graine << 17;
        graine % borne
    };
    for k in 0..300 {
        let (i, v) = (tirer(NOEUDS), moi * 1_000 + k);
        if tirer(8) == 0 {
            let r = (db.session()).execute_cypher(&format!("MATCH (n:P {{i: {i}}}) RETURN n"));
            if let Value::Int64(id) = r.unwrap().rows[0][0] {
                let id = obrain_common::types::NodeId(id as u64);
                db.set_node_property(id, "melange", Value::from("court"));
            }
            continue;
        }
        let geste = match tirer(8) {
            0 => format!("SET n.a = {v}, n.b = 'b{v}'"),
            1 => format!("SET n.texte = '{}'", format!("{v:06}").repeat(60)),
            2 => format!("SET n.vecteur = [{v}.0, 1.0, 2.0]"),
            3 => "REMOVE n.b".to_string(),
            4 => format!("SET n.melange = {v}"),
            5 => format!("SET n.melange = 'mot {v}'"),
            6 => "SET n:Q".to_string(),
            _ => "REMOVE n:Q".to_string(),
        };
        let requete = format!("MATCH (n:P {{i: {i}}}) {geste}");
        let mut session = db.session();
        let r = if tirer(3) == 0 {
            session.begin_transaction().unwrap();
            let r = session.execute_cypher(&requete).map(|_| ());
            if r.is_ok() && tirer(4) > 0 {
                session.commit()
            } else {
                session.rollback().unwrap();
                r
            }
        } else {
            session.execute_cypher(&requete).map(|_| ())
        };
        if !conflit(&r) {
            r.unwrap();
        }
        if moi == 0 && tirer(100) == 0 {
            let _ = db.checkpoint();
        }
    }
}

#[test]
fn tous_lisent_la_meme_chose_quand_ils_se_taisent() {
    if let Ok(role) = std::env::var(ROLE) {
        let (moi, base) = role.split_once(' ').unwrap();
        let db = ObrainDB::open_shared_write(base).unwrap();
        repondre("PRET");
        while let Some(mot) = ordre() {
            if mot == "ecrire" {
                ecrire_au_hasard(&db, moi.parse().unwrap());
                repondre("FAIT");
            } else {
                repondre(&format!("ETAT {}", etat(&db)));
            }
        }
        return;
    }
    let dossier = tempfile::tempdir().unwrap();
    let base = dossier.path().join("base");
    {
        let db = ObrainDB::open(&base).unwrap();
        for i in 0..NOEUDS {
            (db.session()
                .execute_cypher(&format!("CREATE (:P {{i: {i}}})")))
            .unwrap();
        }
        db.close().unwrap();
    }
    let mut enfants: Vec<Enfant> = (0..ECRIVAINS)
        .map(|moi| {
            Enfant::lancer(
                "tous_lisent_la_meme_chose_quand_ils_se_taisent",
                &format!("{moi} {}", base.display()),
            )
        })
        .collect();
    for e in &mut enfants {
        e.dire("ecrire");
    }
    for e in &mut enfants {
        e.attendre("FAIT");
    }
    let lecteur = etat(&ObrainDB::open_read_only(&base).unwrap());
    for (moi, e) in enfants.iter_mut().enumerate() {
        e.dire("lire");
        assert_eq!(e.attendre("ETAT"), lecteur, "écrivain {moi}");
    }
    enfants.into_iter().for_each(Enfant::finir);
    assert_eq!(etat(&ObrainDB::open(&base).unwrap()), lecteur, "rouverte");
}
