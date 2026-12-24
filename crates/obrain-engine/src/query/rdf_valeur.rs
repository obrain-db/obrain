//! Un terme RDF, écrit dans une [`Value`].
//!
//! Une colonne porte des valeurs du moteur. Un entier, un booléen, un double ou un texte simple
//! s'y écrivent tels quels. Ce qu'elles ne savent pas dire (un IRI, un nœud anonyme, une langue,
//! un autre type) s'écrit en texte, derrière une marque : deux termes différents donnent
//! toujours deux valeurs différentes, et le terme se relit tel qu'il était.
//!
//! Une colonne ne gardait que le texte d'un terme. `"Alix"@fr` perdait sa langue et
//! `"2026-12-23"^^xsd:date` son type, à la lecture comme à l'écriture (obrain#574).

use obrain_common::types::{Timestamp, Value};

/// Un caractère de contrôle, qu'aucun texte ne porte en tête.
const MARQUE: &str = "\u{1}";

pub(crate) const XSD: &str = "http://www.w3.org/2001/XMLSchema#";

/// Ce que dit le texte d'une valeur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ecrit<'a> {
    Iri(&'a str),
    /// L'identifiant d'un nœud anonyme.
    Anonyme(&'a str),
    Texte(&'a str),
    Langue {
        texte: &'a str,
        langue: &'a str,
    },
    /// Un littéral dont le type n'a pas de valeur du moteur qui le rende à l'identique.
    Type {
        texte: &'a str,
        datatype: &'a str,
    },
}

/// Une valeur marquée. Chaque terme lu passe par ici.
fn marquee(parties: &[&str]) -> Value {
    Value::String(parties.concat().into())
}

/// L'IRI `texte`.
pub(crate) fn iri(texte: &str) -> Value {
    marquee(&[MARQUE, "I", texte])
}

/// Le nœud anonyme `id`.
pub(crate) fn anonyme(id: &str) -> Value {
    marquee(&[MARQUE, "B", id])
}

/// Un littéral. Sans type ni langue, c'est un texte simple.
pub(crate) fn litteral(texte: &str, datatype: Option<&str>, langue: Option<&str>) -> Value {
    if let Some(langue) = langue {
        return marquee(&[MARQUE, "L", langue, MARQUE, texte]);
    }
    let nom = datatype.and_then(|datatype| datatype.strip_prefix(XSD));
    // Une valeur du moteur ne remplace le texte que si elle le rend à l'identique : « 07 » est un
    // autre terme que « 7 ».
    let exacte = |valeur: Value, rendu: String| (rendu == texte).then_some(valeur);
    let valeur = match (datatype, nom) {
        (None, _) | (_, Some("string")) if texte.starts_with(MARQUE) => {
            Some(marquee(&[MARQUE, "S", texte]))
        }
        (None, _) | (_, Some("string")) => Some(Value::from(texte)),
        (_, Some("integer")) => {
            (texte.parse::<i64>().ok()).and_then(|n| exacte(Value::Int64(n), n.to_string()))
        }
        (_, Some("double")) => (texte.parse::<f64>().ok())
            .filter(|x| x.is_finite())
            .and_then(|x| exacte(Value::Float64(x), x.to_string())),
        (_, Some("boolean")) => (texte.parse::<bool>().ok()).map(Value::Bool),
        _ => None,
    };
    valeur.unwrap_or_else(|| marquee(&[MARQUE, "T", datatype.unwrap_or_default(), MARQUE, texte]))
}

/// Relit le texte d'une valeur.
pub(crate) fn lire(texte: &str) -> Ecrit<'_> {
    let marque = texte.strip_prefix(MARQUE);
    let Some((sorte, suite)) = marque.and_then(|suite| suite.split_at_checked(1)) else {
        return Ecrit::Texte(texte);
    };
    let deux = || suite.split_once(MARQUE);
    match sorte {
        "I" => Ecrit::Iri(suite),
        "B" => Ecrit::Anonyme(suite),
        "S" => Ecrit::Texte(suite),
        "L" => deux().map_or(Ecrit::Texte(texte), |(langue, texte)| Ecrit::Langue {
            texte,
            langue,
        }),
        "T" => deux().map_or(Ecrit::Texte(texte), |(datatype, texte)| Ecrit::Type {
            texte,
            datatype,
        }),
        // Un texte que ce module n'a pas écrit.
        _ => Ecrit::Texte(texte),
    }
}

/// Un terme qu'une valeur du moteur ne sait pas dire, écrit comme en N-Triples.
pub(crate) fn lisible(valeur: &Value) -> Option<String> {
    let Value::String(ecrit) = valeur else {
        return None;
    };
    Some(match lire(ecrit) {
        Ecrit::Texte(_) => return None,
        Ecrit::Iri(iri) => format!("<{iri}>"),
        Ecrit::Anonyme(id) => format!("_:{id}"),
        Ecrit::Langue { texte, langue } => format!("{texte:?}@{langue}"),
        Ecrit::Type { texte, datatype } => format!("{texte:?}^^<{datatype}>"),
    })
}

/// Un nombre que rien ne laisse prévoir.
pub(crate) fn hasard() -> u64 {
    use std::hash::{BuildHasher, Hasher, RandomState};
    use std::sync::atomic::{AtomicU64, Ordering};
    static NUMERO: AtomicU64 = AtomicU64::new(0);
    // Chaque `RandomState` a ses clés ; le numéro sépare deux appels d'une même horloge.
    let mut hacheur = RandomState::new().build_hasher();
    hacheur.write_u64(NUMERO.fetch_add(1, Ordering::Relaxed));
    hacheur.write_i64(Timestamp::now().as_nanos());
    hacheur.finish()
}

/// Un UUID tiré au sort (version 4).
pub(crate) fn uuid() -> String {
    let hexa = format!("{:016x}{:016x}", hasard(), hasard());
    format!(
        "{}-{}-4{}-a{}-{}",
        &hexa[..8],
        &hexa[8..12],
        &hexa[13..16],
        &hexa[17..20],
        &hexa[20..]
    )
}

/// L'identifiant d'un nœud anonyme que la base n'a pas : elle en garde d'autres sessions.
pub(crate) fn noeud_neuf() -> String {
    format!("n{:016x}{:016x}", hasard(), hasard())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn un_nombre_s_ecrit_comme_un_nombre_s_il_garde_son_texte() {
        let type_ = |texte: &str, nom: &str| litteral(texte, Some(&format!("{XSD}{nom}")), None);
        for (valeur, attendue) in [
            (type_("7", "integer"), Value::Int64(7)),
            (type_("-3", "integer"), Value::Int64(-3)),
            (type_("1.5", "double"), Value::Float64(1.5)),
            (type_("true", "boolean"), Value::Bool(true)),
            (type_("été", "string"), Value::from("été")),
            (litteral("été", None, None), Value::from("été")),
        ] {
            assert_eq!(valeur, attendue);
        }
        for (texte, nom) in [
            ("07", "integer"),
            ("99999999999999999999", "integer"),
            ("abc", "integer"),
            ("1.50", "double"),
            ("NaN", "double"),
            ("1", "boolean"),
            ("1.10", "decimal"),
            ("2026-12-23", "date"),
        ] {
            let Value::String(ecrit) = type_(texte, nom) else {
                panic!("{texte} {nom}");
            };
            let datatype = format!("{XSD}{nom}");
            let datatype = datatype.as_str();
            assert_eq!(lire(&ecrit), Ecrit::Type { texte, datatype });
        }
    }

    /// `EXPLAIN` montre un terme comme la requête l'écrit.
    #[test]
    fn un_terme_s_ecrit_lisiblement() {
        for (valeur, attendu) in [
            (iri("http://ex.org/a"), "<http://ex.org/a>"),
            (anonyme("b0"), "_:b0"),
            (
                litteral("un \"mot\"", None, Some("fr")),
                r#""un \"mot\""@fr"#,
            ),
            (
                litteral("2026-12-23", Some("http://ex.org/date"), None),
                "\"2026-12-23\"^^<http://ex.org/date>",
            ),
        ] {
            assert_eq!(lisible(&valeur).as_deref(), Some(attendu));
        }
        assert_eq!(lisible(&Value::from("texte")), None);
        assert_eq!(lisible(&Value::Int64(1)), None);
    }

    #[test]
    fn deux_tirages_different() {
        let uns: std::collections::HashSet<String> = (0..1000).map(|_| noeud_neuf()).collect();
        assert_eq!(uns.len(), 1000);
        let uuid = uuid();
        let longueurs: Vec<usize> = uuid.split('-').map(str::len).collect();
        assert_eq!(longueurs, [8, 4, 4, 4, 12]);
        assert_eq!(uuid.as_bytes()[14], b'4', "{uuid}");
    }

    #[test]
    fn chaque_terme_se_relit() {
        let texte_de = |valeur: Value| match valeur {
            Value::String(texte) => texte.to_string(),
            autre => panic!("{autre:?}"),
        };
        for texte in ["", "http://ex.org/a", "été 🦀", "\u{1}I", "a\u{1}b"] {
            let langue = "fr";
            assert_eq!(lire(&texte_de(iri(texte))), Ecrit::Iri(texte));
            assert_eq!(lire(&texte_de(anonyme(texte))), Ecrit::Anonyme(texte));
            assert_eq!(
                lire(&texte_de(litteral(texte, None, None))),
                Ecrit::Texte(texte)
            );
            assert_eq!(
                lire(&texte_de(litteral(texte, None, Some(langue)))),
                Ecrit::Langue { texte, langue }
            );
            let datatype = "http://ex.org/type";
            assert_eq!(
                lire(&texte_de(litteral(texte, Some(datatype), None))),
                Ecrit::Type { texte, datatype }
            );
        }
        // Des marques que ce module n'écrit pas.
        for texte in ["\u{1}", "\u{1}X", "\u{1}Lfr"] {
            assert_eq!(lire(texte), Ecrit::Texte(texte));
        }
    }
}
