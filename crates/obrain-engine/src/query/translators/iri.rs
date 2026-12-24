//! L'IRI que désigne une référence relative, depuis celui d'un `BASE` (RFC 3986, section 5.2).

/// L'IRI que désigne `reference` depuis `base`. Une référence qui a un schéma se suffit.
pub(in crate::query) fn resoudre(base: &str, reference: &str) -> String {
    let (Some((schema, suite)), None) = (schema(base), self::schema(reference)) else {
        return reference.to_string();
    };
    if reference.starts_with("//") {
        return format!("{schema}:{reference}");
    }
    let (autorite, suite) = match suite.strip_prefix("//") {
        Some(apres) => {
            let fin = apres.find(['/', '?', '#']).unwrap_or(apres.len());
            suite.split_at("//".len() + fin)
        }
        None => ("", suite),
    };
    let (chemin, requete, _) = morceaux(suite);
    let (vers, sa_requete, fragment) = morceaux(reference);
    let (chemin, requete) = if vers.is_empty() {
        let requete = if sa_requete.is_empty() {
            requete
        } else {
            sa_requete
        };
        (chemin.to_string(), requete)
    } else if vers.starts_with('/') {
        (sans_points(vers), sa_requete)
    } else {
        // À côté du dernier segment de la base.
        let dossier = match chemin.rfind('/') {
            Some(fin) => &chemin[..=fin],
            None if autorite.is_empty() => "",
            None => "/",
        };
        (sans_points(&format!("{dossier}{vers}")), sa_requete)
    };
    format!("{schema}:{autorite}{chemin}{requete}{fragment}")
}

/// Le schéma d'un IRI, et ce qui suit son « : ».
fn schema(iri: &str) -> Option<(&str, &str)> {
    let (schema, suite) = iri.split_once(':')?;
    let permis = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.');
    let commence = schema.starts_with(|c: char| c.is_ascii_alphabetic());
    (commence && schema.chars().all(permis)).then_some((schema, suite))
}

/// Le chemin, la requête avec son « ? », et le fragment avec son « # ».
fn morceaux(texte: &str) -> (&str, &str, &str) {
    let (texte, fragment) = texte.split_at(texte.find('#').unwrap_or(texte.len()));
    let (chemin, requete) = texte.split_at(texte.find('?').unwrap_or(texte.len()));
    (chemin, requete, fragment)
}

/// Un chemin, où `.` reste sur place et `..` remonte d'un segment.
fn sans_points(chemin: &str) -> String {
    let mut segments = Vec::new();
    let mut suivants = chemin.split('/').peekable();
    while let Some(segment) = suivants.next() {
        let point = matches!(segment, "." | "..");
        if segment == ".." && segments.len() > 1 {
            segments.pop();
        }
        if !point {
            segments.push(segment);
        } else if suivants.peek().is_none() {
            // `a/b/..` désigne le dossier `a/`.
            segments.push("");
        }
    }
    segments.join("/")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Les exemples de la RFC 3986, sections 5.4.1 et 5.4.2.
    #[test]
    fn une_reference_se_resout_comme_dit_la_rfc() {
        for (reference, attendue) in [
            ("g:h", "g:h"),
            ("g", "http://a/b/c/g"),
            ("./g", "http://a/b/c/g"),
            ("g/", "http://a/b/c/g/"),
            ("/g", "http://a/g"),
            ("//g", "http://g"),
            ("?y", "http://a/b/c/d;p?y"),
            ("g?y", "http://a/b/c/g?y"),
            ("#s", "http://a/b/c/d;p?q#s"),
            ("g#s", "http://a/b/c/g#s"),
            ("g?y#s", "http://a/b/c/g?y#s"),
            (";x", "http://a/b/c/;x"),
            ("g;x", "http://a/b/c/g;x"),
            ("g;x?y#s", "http://a/b/c/g;x?y#s"),
            ("", "http://a/b/c/d;p?q"),
            (".", "http://a/b/c/"),
            ("./", "http://a/b/c/"),
            ("..", "http://a/b/"),
            ("../", "http://a/b/"),
            ("../g", "http://a/b/g"),
            ("../..", "http://a/"),
            ("../../", "http://a/"),
            ("../../g", "http://a/g"),
            ("../../../g", "http://a/g"),
            ("../../../../g", "http://a/g"),
            ("/./g", "http://a/g"),
            ("/../g", "http://a/g"),
            ("g.", "http://a/b/c/g."),
            (".g", "http://a/b/c/.g"),
            ("g..", "http://a/b/c/g.."),
            ("..g", "http://a/b/c/..g"),
            ("./../g", "http://a/b/g"),
            ("./g/.", "http://a/b/c/g/"),
            ("g/./h", "http://a/b/c/g/h"),
            ("g/../h", "http://a/b/c/h"),
            ("g;x=1/./y", "http://a/b/c/g;x=1/y"),
            ("g;x=1/../y", "http://a/b/c/y"),
            ("g?y/./x", "http://a/b/c/g?y/./x"),
            ("g?y/../x", "http://a/b/c/g?y/../x"),
            ("g#s/./x", "http://a/b/c/g#s/./x"),
            ("g#s/../x", "http://a/b/c/g#s/../x"),
            ("http:g", "http:g"),
        ] {
            assert_eq!(
                resoudre("http://a/b/c/d;p?q", reference),
                attendue,
                "{reference}"
            );
        }
    }

    #[test]
    fn une_base_sans_chemin_ou_sans_schema() {
        for (base, reference, attendue) in [
            ("http://ex.org", "a", "http://ex.org/a"),
            ("http://ex.org#x", "#y", "http://ex.org#y"),
            ("http://ex.org/été/", "à#é", "http://ex.org/été/à#é"),
            ("urn:a:b", "c", "urn:c"),
            // Rien à quoi la rapporter.
            ("sans/schema", "a", "a"),
            ("", "a", "a"),
        ] {
            assert_eq!(resoudre(base, reference), attendue, "{base} {reference}");
        }
    }
}
