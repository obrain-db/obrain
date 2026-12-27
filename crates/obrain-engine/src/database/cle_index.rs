//! La clé d'un index en mémoire : `étiquette:propriété`.
//!
//! Un `:` de l'étiquette y devient `%3A`, et un `%`, `%25` : le premier `:` sépare toujours les
//! deux. Sans cela, l'étiquette `schema:Personne` se relisait `schema`, et une écriture
//! n'atteignait plus son index.

use std::borrow::Cow;

fn etiquette_ecrite(etiquette: &str) -> Cow<'_, str> {
    if etiquette.contains([':', '%']) {
        Cow::Owned(etiquette.replace('%', "%25").replace(':', "%3A"))
    } else {
        Cow::Borrowed(etiquette)
    }
}

/// La clé de l'index de `propriete` sur `etiquette`. Avec une propriété vide, ce par quoi
/// commencent toutes celles de l'étiquette.
pub(crate) fn cle_index(etiquette: &str, propriete: &str) -> String {
    format!("{}:{propriete}", etiquette_ecrite(etiquette))
}

/// L'étiquette et la propriété d'une clé faite par [`cle_index`].
pub(crate) fn lire_cle(cle: &str) -> Option<(Cow<'_, str>, &str)> {
    let (etiquette, propriete) = cle.split_once(':')?;
    let etiquette = if etiquette.contains('%') {
        Cow::Owned(etiquette.replace("%3A", ":").replace("%25", "%"))
    } else {
        Cow::Borrowed(etiquette)
    };
    Some((etiquette, propriete))
}

/// Cette clé est-elle celle d'un index sur `propriete` ? Sans allouer : une écriture le demande
/// pour chaque index.
#[cfg(any(feature = "text-index", feature = "vector-index", test))]
pub(crate) fn porte_sur(cle: &str, propriete: &str) -> bool {
    cle.split_once(':').is_some_and(|(_, p)| p == propriete)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn une_cle_par_couple_et_un_couple_par_cle() {
        let noms = ["a", "a:b", "b:c", "a%3Ab", "a%3A", "%", ":", "", "é:%25"];
        let mut vues = std::collections::HashSet::new();
        for etiquette in noms {
            for propriete in noms {
                let cle = cle_index(etiquette, propriete);
                let (e, p) = lire_cle(&cle).unwrap();
                assert_eq!((e.as_ref(), p), (etiquette, propriete), "{cle}");
                assert!(cle.starts_with(&cle_index(etiquette, "")));
                assert_eq!(noms.iter().filter(|p| porte_sur(&cle, p)).count(), 1);
                assert!(vues.insert(cle));
            }
        }
    }
}
