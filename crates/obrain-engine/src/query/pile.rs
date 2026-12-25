//! Une requête longue se joue sur une pile à sa mesure (obrain#586).
//!
//! L'analyse, la traduction, la planification, l'exécution et la libération descendent dans
//! l'arbre de la requête par récursion. Un `OR` de 600 termes, un `CREATE` de 500 paires ou un
//! motif de 60 sauts demandaient plus de 2 Mio de pile, ce que reçoit un fil de travail : le
//! processus s'arrêtait, sans erreur à rattraper.
//!
//! Aucune de ces récursions n'est bornée ici. À l'entrée d'une requête, son texte donne un
//! majorant de ce que ses chaînes peuvent demander. Si la pile qui reste est plus courte, la
//! requête entière est jouée sur une pile neuve, rendue à la fin.
//!
//! ## Ce que ça coûte
//!
//! Mesuré (24/12/2026, x86-64, profil optimisé) :
//!
//! | Cas | Coût |
//! |---|---|
//! | requête de moins de [`SEUIL`] octets | une comparaison de longueur |
//! | requête plus longue, pile suffisante | une lecture de son texte, et 4 ns pour lire la pile restante |
//! | requête jouée sur une pile neuve | 13 µs, quelle que soit la taille réservée (de 1 à 256 Mio) |
//!
//! La pile neuve est une réservation d'adresses : seules les pages touchées sont de la mémoire.
//! Une estimation trop haute ne coûte donc que l'échange de pile, pas sa taille. Une estimation
//! trop basse laisse la requête déborder comme avant. D'où le parti pris du compte : il ne lit
//! pas la syntaxe, ne saute ni les chaînes ni les commentaires, et compte tout ce qui peut
//! allonger une chaîne.
//!
//! ## Ce qui allonge une chaîne
//!
//! Les crochets imbriqués sont bornés ailleurs
//! (`obrain_adapters::query::imbrication`, 64 niveaux). Restent les écritures qui s'empilent
//! sans crochets : `a OR b OR …`, `x + y + …`, `NOT NOT …`, `WITH … WITH …`, `(a), (b), …`,
//! `-[:T]->()-[:T]->…`, `l[0][0]…`, et, selon l'écriture, les étapes de Gremlin et les triplets
//! de SPARQL. La liste est celle de `tests/pile_longue_586.rs`, qui joue chacune sur un fil de
//! 2 Mio.

// Sur wasm32, il n'y a pas de pile à échanger : rien de ce qui suit n'y est appelé.
#![cfg_attr(target_arch = "wasm32", allow(dead_code))]

/// L'écriture d'une requête : ce qui allonge une chaîne n'est pas partout la même chose.
// Sans Gremlin ou sans SPARQL, leur écriture n'est demandée par personne.
#[cfg_attr(not(all(feature = "gremlin", feature = "sparql")), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Ecriture {
    /// GQL, Cypher, SQL/PGQ, GraphQL : des clauses, des opérateurs, des motifs.
    Clauses,
    /// Gremlin : une étape par point.
    Etapes,
    /// SPARQL : des triplets que séparent `.` et `;`.
    Triplets,
}

impl From<crate::query::processor::QueryLanguage> for Ecriture {
    fn from(langue: crate::query::processor::QueryLanguage) -> Self {
        #[cfg(feature = "gremlin")]
        if langue == crate::query::processor::QueryLanguage::Gremlin {
            return Self::Etapes;
        }
        #[cfg(feature = "sparql")]
        if langue == crate::query::processor::QueryLanguage::Sparql {
            return Self::Triplets;
        }
        let _ = langue;
        Self::Clauses
    }
}

/// En dessous de cette longueur, aucune écriture ne demande plus que la pile d'un fil de
/// travail : le texte n'est pas lu.
const SEUIL: usize = 512;

/// Ce qu'une requête demande sans compter ses chaînes : ses crochets imbriqués, bornés à 64
/// niveaux, et la traversée du moteur.
const SOCLE: usize = 256 * 1024;

/// Pile par maillon d'une chaîne. Mesuré : de 1,8 à 3,8 Kio selon la forme.
const PAR_MAILLON: usize = 4 * 1024;

/// Pile par saut d'un motif (`-[:T]->`), pour un motif court. Mesuré : 8,9 Kio jusqu'à 40
/// sauts.
const PAR_SAUT: usize = 12 * 1024;

/// Ce que chaque saut ajoute au coût de tous les autres : la planification d'un motif coûte
/// plus que linéairement. Mesuré, par saut : 14,9 Kio à 80 sauts, 29,6 à 160, 73,4 à 400.
const PAR_SAUT_ET_PAR_SAUT: usize = 256;

/// La plus grande pile réservée : de quoi descendre trente mille maillons. Au-delà, la requête
/// est jouée avec ce plafond.
#[cfg(target_pointer_width = "64")]
const PLAFOND: usize = 256 * 1024 * 1024;
/// La plus grande pile réservée. Au-delà, la requête est jouée avec ce plafond.
#[cfg(not(target_pointer_width = "64"))]
const PLAFOND: usize = 64 * 1024 * 1024;

/// Ce que les chaînes de `requete` peuvent demander de pile, d'après son seul texte.
pub(crate) fn chaines(requete: &str, ecriture: Ecriture) -> usize {
    let (maillons, tirets) = compter(requete.as_bytes(), ecriture);
    // Un saut s'écrit avec deux tirets (`-[:T]->`, `--`).
    let sauts = tirets.div_ceil(2);
    let par_saut = PAR_SAUT.saturating_add(sauts.saturating_mul(PAR_SAUT_ET_PAR_SAUT));
    (maillons.saturating_mul(PAR_MAILLON)).saturating_add(sauts.saturating_mul(par_saut))
}

/// Les maillons de `octets`, et ses tirets de motif.
///
/// Un maillon : un opérateur écrit en signes (`+ * / % ^ | & ! = < > ~`), une virgule, un mot de
/// [`est_un_maillon`], un tiret d'arithmétique, le deuxième point d'une suite `a.b.c`, le
/// deuxième deux-points d'une suite `n:A:B`, un crochet qui en suit un autre (`l[0][0]`). Un
/// tiret de motif touche un crochet, une parenthèse, un chevron ou un autre tiret.
fn compter(octets: &[u8], ecriture: Ecriture) -> (usize, usize) {
    /// Ce que le compte vient de lire, blancs mis à part.
    #[derive(Clone, Copy, PartialEq)]
    enum Avant {
        Autre,
        Point,
        MotApresUnPoint,
        DeuxPoints,
        MotApresDeuxPoints,
        CrochetFermant,
    }
    let (mut maillons, mut tirets) = (0usize, 0usize);
    let mut avant = Avant::Autre;
    let mut i = 0;
    while i < octets.len() {
        let octet = octets[i];
        let mut apres = Avant::Autre;
        match octet {
            b' ' | b'\t' | b'\n' | b'\r' => apres = avant,
            b'+' | b'*' | b'/' | b'%' | b'^' | b'|' | b'&' | b'!' | b',' | b'=' | b'<' | b'>'
            | b'~' => maillons += 1,
            b';' if ecriture == Ecriture::Triplets => maillons += 1,
            b'.' => {
                let compte = match ecriture {
                    Ecriture::Clauses => avant == Avant::MotApresUnPoint,
                    Ecriture::Etapes => true,
                    // La fin d'un triplet, pas le point d'un IRI ni celui d'un décimal.
                    Ecriture::Triplets => {
                        !(octets.get(i + 1)).is_some_and(|suivant| suivant.is_ascii_alphanumeric())
                    }
                };
                maillons += usize::from(compte);
                apres = Avant::Point;
            }
            b':' => {
                maillons += usize::from(avant == Avant::MotApresDeuxPoints);
                apres = Avant::DeuxPoints;
            }
            b'[' if avant == Avant::CrochetFermant => maillons += 1,
            b']' => apres = Avant::CrochetFermant,
            b'-' => {
                if touche_un_motif(octets, i) {
                    tirets += 1;
                } else {
                    maillons += 1;
                }
            }
            b'a'..=b'z' | b'A'..=b'Z' | b'_' => {
                let debut = i;
                while i < octets.len() && (octets[i].is_ascii_alphanumeric() || octets[i] == b'_') {
                    i += 1;
                }
                if est_un_maillon(&octets[debut..i]) {
                    maillons += 1;
                }
                avant = match avant {
                    Avant::Point => Avant::MotApresUnPoint,
                    Avant::DeuxPoints => Avant::MotApresDeuxPoints,
                    _ => Avant::Autre,
                };
                continue;
            }
            _ => {}
        }
        avant = apres;
        i += 1;
    }
    (maillons, tirets)
}

/// Le tiret au rang `i` touche-t-il, blancs mis à part, ce dont un motif est fait ?
fn touche_un_motif(octets: &[u8], i: usize) -> bool {
    let du_motif = |octet: &u8| matches!(octet, b'[' | b']' | b'(' | b')' | b'<' | b'>' | b'-');
    let blanc = |octet: &&u8| octet.is_ascii_whitespace();
    octets[..i]
        .iter()
        .rev()
        .find(|o| !blanc(o))
        .is_some_and(du_motif)
        || octets[i + 1..]
            .iter()
            .find(|o| !blanc(o))
            .is_some_and(du_motif)
}

/// Un mot qui allonge une chaîne : un opérateur écrit en lettres, ou le début d'une clause.
fn est_un_maillon(mot: &[u8]) -> bool {
    let mut bas = [0u8; 9];
    if !(2..=bas.len()).contains(&mot.len()) {
        return false;
    }
    for (b, c) in bas.iter_mut().zip(mot) {
        *b = c.to_ascii_lowercase();
    }
    matches!(
        &bas[..mot.len()],
        // Opérateurs.
        b"or" | b"and" | b"xor" | b"not" | b"is" | b"in" | b"mod" | b"div" | b"like"
        | b"starts" | b"ends" | b"contains"
        // Expressions qui s'imbriquent sans crochets.
        | b"case" | b"else"
        // Clauses de GQL, de Cypher et de SQL/PGQ.
        | b"match" | b"optional" | b"with" | b"unwind" | b"let" | b"for" | b"filter"
        | b"where" | b"call" | b"yield" | b"return" | b"finish" | b"next" | b"then"
        | b"set" | b"remove" | b"delete" | b"detach" | b"create" | b"insert" | b"merge"
        | b"foreach" | b"load" | b"use" | b"union" | b"except" | b"intersect"
        | b"otherwise" | b"select" | b"from" | b"join"
        // SPARQL.
        | b"minus" | b"graph" | b"service" | b"bind" | b"values" | b"exists"
    )
}

/// Joue `f`, qui traite `requete`, sur une pile assez longue pour elle.
pub(crate) fn a_la_mesure<T>(requete: &str, ecriture: Ecriture, f: impl FnOnce() -> T) -> T {
    #[cfg(not(target_arch = "wasm32"))]
    if requete.len() >= SEUIL {
        return agrandir(zone(requete, ecriture), f);
    }
    // Sans pile à échanger (wasm32), la requête se joue sur place, comme avant.
    #[cfg(target_arch = "wasm32")]
    let _ = (requete, ecriture);
    f()
}

/// La pile qui doit rester pour que `requete` se joue sur place : le socle, et deux fois ce que
/// ses chaînes ont demandé là où elles ont été mesurées (autre cible, autre profil).
fn zone(requete: &str, ecriture: Ecriture) -> usize {
    SOCLE.saturating_add(chaines(requete, ecriture).saturating_mul(2))
}

#[cfg(not(target_arch = "wasm32"))]
fn agrandir<T>(zone: usize, f: impl FnOnce() -> T) -> T {
    let zone = zone.min(PLAFOND - SOCLE);
    match stacker::remaining_stack() {
        Some(reste) if reste >= zone => f(),
        // Pile trop courte, ou de longueur inconnue sur cette cible.
        _ => sur_une_pile_neuve(zone + SOCLE, f),
    }
}

/// Joue `f` sur une pile de `taille` octets, rendue ensuite.
///
/// Si la pile ne peut pas être réservée (`stacker` panique alors, avant d'appeler `f`), `f`
/// est jouée sur place, comme avant : jamais pire. Une panique de `f` elle-même est rendue
/// telle quelle.
#[cfg(not(target_arch = "wasm32"))]
fn sur_une_pile_neuve<T>(taille: usize, f: impl FnOnce() -> T) -> T {
    let mut f = Some(f);
    let essai = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        stacker::grow(taille, || (f.take().expect("jouée une seule fois"))())
    }));
    match essai {
        Ok(rendu) => rendu,
        Err(panique) => match f.take() {
            Some(f) => f(),
            None => std::panic::resume_unwind(panique),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::Ecriture::{Clauses, Etapes, Triplets};
    use super::*;

    fn maillons(requete: &str, ecriture: Ecriture) -> (usize, usize) {
        compter(requete.as_bytes(), ecriture)
    }

    #[test]
    fn une_requete_courte_n_est_pas_lue() {
        let courte = format!("RETURN {}", vec!["1"; 200].join("+"));
        assert!(courte.len() < SEUIL);
        // Jouée sur place : la pile restante ne bouge pas d'un échange de pile.
        let dehors = stacker::remaining_stack().unwrap();
        let dedans = a_la_mesure(&courte, Clauses, || stacker::remaining_stack().unwrap());
        assert!(dehors.abs_diff(dedans) < 64 * 1024, "{dehors} {dedans}");
    }

    #[test]
    fn chaque_maillon_compte() {
        let ou = vec!["n.a"; 600].join(" OR ");
        assert_eq!(maillons(&ou, Clauses), (599, 0));
        assert_eq!(maillons(&ou.to_lowercase(), Clauses), (599, 0));
        // Un mot qui contient « or » n'en est pas un.
        assert_eq!(maillons("order sword xor_ candy fort", Clauses), (0, 0));
        // Signes, virgules, clauses.
        assert_eq!(maillons("1+1 * 2 / 3 % 4 ^ 5", Clauses), (5, 0));
        assert_eq!(maillons("'a' || 'b'", Clauses), (2, 0));
        assert_eq!(maillons("[1, 2, 3]", Clauses), (2, 0));
        assert_eq!(maillons("NOT NOT true", Clauses), (2, 0));
        // Cypher enchaîne les comparaisons : `1 < 2 <= 3`, `'a' =~ 'b'`.
        assert_eq!(maillons("1 < 2 <= 3 <> 4", Clauses), (5, 0));
        assert_eq!(maillons("'a' =~ 'b'", Clauses), (2, 0));
        assert_eq!(
            maillons("MATCH (n) WITH n UNWIND [1] AS x RETURN x", Clauses),
            (4, 0)
        );
        assert_eq!(
            maillons(
                "CASE WHEN a THEN 1 ELSE CASE WHEN b THEN 2 ELSE 3 END END",
                Clauses
            ),
            (6, 0)
        );
        assert_eq!(chaines(&ou, Clauses), 599 * PAR_MAILLON);
    }

    #[test]
    fn un_tiret_est_un_saut_ou_une_soustraction() {
        // Deux tirets par saut.
        assert_eq!(maillons("(a)-[:T]-(b)-[:U]-(c)", Clauses), (0, 4));
        assert_eq!(maillons("(a)--(b)--(c)--(d)", Clauses), (0, 6));
        assert_eq!(maillons("(a) - [:T] - (b)", Clauses), (0, 2));
        // Le chevron d'une flèche compte en plus, comme une comparaison.
        assert_eq!(maillons("(a)-[:T]->(b)<--(c)", Clauses), (2, 4));
        // Arithmétique, identifiants et dates : des maillons, pas des sauts.
        assert_eq!(maillons("1-1 - 2", Clauses), (2, 0));
        assert_eq!(maillons("'2026-12-24'", Clauses), (2, 0));
        assert_eq!(maillons("'3f2a-11c0-9d7e'", Clauses), (2, 0));
        // Dans le doute (une parenthèse à côté), un saut : il coûte plus cher.
        assert_eq!(maillons("(a.x) - (b.y)", Clauses), (0, 1));
        let motif = format!("MATCH (a){} RETURN a", "-[:T]-()".repeat(100));
        assert_eq!(
            chaines(&motif, Clauses),
            2 * PAR_MAILLON + 100 * (PAR_SAUT + 100 * PAR_SAUT_ET_PAR_SAUT)
        );
        // Au-dessus de ce qui a été mesuré : 400 sauts ont demandé 29 Mio.
        let long = format!("MATCH (a){} RETURN a", "-[:T]->()".repeat(400));
        assert!(chaines(&long, Clauses) > 29 * 1024 * 1024);
    }

    #[test]
    fn les_suites_de_points_et_de_crochets() {
        // Une propriété, un nom qualifié : rien. Une suite : un maillon par point de plus.
        assert_eq!(maillons("n.nom + m.nom", Clauses), (1, 0));
        assert_eq!(maillons("a.b.c.d", Clauses), (2, 0));
        assert_eq!(maillons("a . b . c", Clauses), (1, 0));
        assert_eq!(maillons("1.5 + 2.5", Clauses), (1, 0));
        // Un rang, rien ; une suite de rangs, un maillon par crochet de plus.
        assert_eq!(maillons("l[0]", Clauses), (0, 0));
        assert_eq!(maillons("l[0][1] [2]", Clauses), (2, 0));
        // Une étiquette, un type, une carte : rien. Une suite d'étiquettes : un maillon par
        // étiquette de plus.
        assert_eq!(maillons("(n:A)-[:T]-(m:B {a: 1, b: x})", Clauses), (1, 2));
        assert_eq!(maillons("WHERE n:A:B:C", Clauses), (3, 0));
        assert_eq!(maillons("(n :A :B)", Clauses), (1, 0));
        // Gremlin : chaque étape. SPARQL : chaque triplet, pas les points d'un IRI.
        assert_eq!(maillons("g.V().out().out()", Etapes), (3, 0));
        assert_eq!(maillons("?s :p ?o . ?s :q ?r ; :t ?u", Triplets), (2, 0));
        // Trois barres obliques et deux chevrons pour l'IRI, puis la fin du triplet.
        assert_eq!(maillons("?s <http://e.org/p.q> 1.5 .", Triplets), (6, 0));
        assert_eq!(maillons("?s :p ?o ; :q ?r", Clauses), (0, 0));
    }

    #[test]
    fn la_requete_est_jouee_et_son_resultat_rendu() {
        assert_eq!(a_la_mesure("RETURN 1", Clauses, || 7), 7);
        let longue = format!("RETURN {}", vec!["1"; 5_000].join("+"));
        assert_eq!(a_la_mesure(&longue, Clauses, || longue.len()), longue.len());
    }

    /// Sur un fil de 256 Kio, une récursion qui demande 4 Mio passe sur une pile neuve.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn une_recursion_profonde_passe_sur_un_fil_a_petite_pile() {
        fn descendre(n: usize) -> usize {
            let tampon = [n as u8; 1024];
            if n == 0 {
                usize::from(tampon[0])
            } else {
                descendre(n - 1) + usize::from(std::hint::black_box(tampon)[0] != u8::MAX)
            }
        }
        let fil = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| agrandir(16 * 1024 * 1024, || descendre(4_000)))
            .unwrap();
        assert!(fil.join().unwrap() > 0);
    }

    /// Une panique de la requête sort telle quelle de la pile neuve.
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn une_panique_traverse_la_pile_neuve() {
        let rendu = std::panic::catch_unwind(|| {
            sur_une_pile_neuve(1024 * 1024, || -> usize { panic!("la requête panique") })
        });
        let message = rendu.unwrap_err();
        assert_eq!(
            message.downcast_ref::<&str>().copied(),
            Some("la requête panique")
        );
    }

    /// Une pile qu'on ne peut pas réserver : la requête se joue sur place.
    #[cfg(all(not(target_arch = "wasm32"), target_pointer_width = "64"))]
    #[test]
    fn sans_pile_neuve_la_requete_se_joue_sur_place() {
        // Plus d'adresses que la machine n'en a.
        assert_eq!(sur_une_pile_neuve(usize::MAX / 2, || 7), 7);
    }
}
