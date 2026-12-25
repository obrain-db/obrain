//! Integration tests for SPARQL parser.

#[cfg(feature = "sparql")]
mod tests {
    use obrain_adapters::query::sparql::{self, ast};

    #[test]
    fn test_parse_simple_select() {
        let query = "SELECT ?x WHERE { ?x ?y ?z }";
        let result = sparql::parse(query);
        assert!(result.is_ok());
        let ast = result.unwrap();
        assert!(matches!(ast.query_form, ast::QueryForm::Select(_)));
    }

    #[test]
    fn test_parse_select_with_multiple_prefixes() {
        let query = r#"
            PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>
            PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            SELECT ?name ?age
            WHERE {
                ?person rdf:type foaf:Person .
                ?person foaf:name ?name .
                OPTIONAL { ?person foaf:age ?age }
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
        let ast = result.unwrap();
        assert_eq!(ast.prefixes.len(), 3);
    }

    #[test]
    fn test_parse_complex_filter() {
        let query = r#"
            SELECT ?x ?y
            WHERE {
                ?x ?p ?y
                FILTER(?y > 10 && ?y < 100)
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_union_query() {
        let query = r#"
            SELECT ?name
            WHERE {
                { ?x <http://xmlns.com/foaf/0.1/name> ?name }
                UNION
                { ?x <http://xmlns.com/foaf/0.1/givenName> ?name }
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_aggregation() {
        let query = r#"
            SELECT ?category (COUNT(?item) AS ?count) (AVG(?price) AS ?avgPrice)
            WHERE {
                ?item <http://example.org/category> ?category .
                ?item <http://example.org/price> ?price
            }
            GROUP BY ?category
            HAVING (COUNT(?item) > 5)
            ORDER BY DESC(?count)
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
        if let ast::QueryForm::Select(select) = result.unwrap().query_form {
            assert!(select.solution_modifiers.group_by.is_some());
            assert!(select.solution_modifiers.having.is_some());
            assert!(select.solution_modifiers.order_by.is_some());
        } else {
            panic!("Expected SELECT query");
        }
    }

    #[test]
    fn test_parse_property_paths() {
        let query = r#"
            SELECT ?ancestor
            WHERE {
                ?x <http://example.org/parent>+ ?ancestor
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_ask_query() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            ASK {
                ?person foaf:name "Alix" .
                ?person foaf:knows ?friend
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
        assert!(matches!(result.unwrap().query_form, ast::QueryForm::Ask(_)));
    }

    #[test]
    fn test_parse_construct_query() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            CONSTRUCT {
                ?person foaf:fullName ?name
            }
            WHERE {
                ?person foaf:firstName ?first .
                ?person foaf:lastName ?last
                BIND(CONCAT(?first, " ", ?last) AS ?name)
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
        assert!(matches!(
            result.unwrap().query_form,
            ast::QueryForm::Construct(_)
        ));
    }

    #[test]
    fn test_parse_describe_query() {
        let query = r#"
            PREFIX foaf: <http://xmlns.com/foaf/0.1/>
            DESCRIBE ?person
            WHERE {
                ?person foaf:name "Alix"
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
        assert!(matches!(
            result.unwrap().query_form,
            ast::QueryForm::Describe(_)
        ));
    }

    #[test]
    fn test_parse_subquery() {
        let query = r#"
            SELECT ?name ?maxAge
            WHERE {
                ?person <http://xmlns.com/foaf/0.1/name> ?name .
                {
                    SELECT (MAX(?age) AS ?maxAge)
                    WHERE {
                        ?p <http://xmlns.com/foaf/0.1/age> ?age
                    }
                }
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_values_clause() {
        let query = r#"
            SELECT ?name
            WHERE {
                VALUES ?person { <http://example.org/alix> <http://example.org/gus> }
                ?person <http://xmlns.com/foaf/0.1/name> ?name
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_minus() {
        let query = r#"
            SELECT ?name
            WHERE {
                ?person <http://xmlns.com/foaf/0.1/name> ?name
                MINUS {
                    ?person <http://xmlns.com/foaf/0.1/knows> <http://example.org/gus>
                }
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_bind() {
        let query = r#"
            SELECT ?name ?upperName
            WHERE {
                ?person <http://xmlns.com/foaf/0.1/name> ?name
                BIND(UCASE(?name) AS ?upperName)
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_error_unclosed_brace() {
        let query = "SELECT ?x WHERE { ?x ?y ?z";
        let result = sparql::parse(query);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_error_invalid_query_form() {
        let query = "INVALID ?x WHERE { ?x ?y ?z }";
        let result = sparql::parse(query);
        assert!(result.is_err());
    }

    #[test]
    fn test_parse_string_functions() {
        let query = r#"
            SELECT ?name (STRLEN(?name) AS ?len) (UCASE(?name) AS ?upper)
            WHERE {
                ?x <http://xmlns.com/foaf/0.1/name> ?name
                FILTER(CONTAINS(?name, "Alix"))
                FILTER(STRSTARTS(?name, "A"))
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    #[test]
    fn test_parse_numeric_functions() {
        let query = r#"
            SELECT ?val (ABS(?val) AS ?absVal) (ROUND(?val) AS ?rounded)
            WHERE {
                ?x <http://example.org/value> ?val
                FILTER(?val >= FLOOR(?val))
            }
        "#;
        let result = sparql::parse(query);
        assert!(result.is_ok());
    }

    /// La requête `PREFIX : <http://e/> requete`.
    fn lire(requete: &str) -> ast::QueryForm {
        sparql::parse(&format!("PREFIX : <http://e/> {requete}"))
            .unwrap_or_else(|erreur| panic!("{requete} : {erreur}"))
            .query_form
    }

    /// Le `WHERE` d'un `SELECT`.
    fn motif(texte: &str) -> ast::GraphPattern {
        match lire(&format!("SELECT * WHERE {{ {texte} }}")) {
            ast::QueryForm::Select(select) => select.where_clause,
            autre => panic!("{texte} : {autre:?}"),
        }
    }

    fn triplets(texte: &str) -> Vec<ast::TriplePattern> {
        match motif(texte) {
            ast::GraphPattern::Basic(triplets) => triplets,
            autre => panic!("{texte} : {autre:?}"),
        }
    }

    /// `IF` était lu comme un nom préfixé, et refusé (obrain#574).
    #[test]
    fn un_mot_sans_deux_points_est_une_fonction() {
        let ast::GraphPattern::Group(elements) = motif("?x :n ?v BIND(IF(?v > 1, 'a', 'b') AS ?o)")
        else {
            panic!("deux éléments");
        };
        assert!(matches!(
            &elements[1],
            ast::GraphPattern::Bind {
                expression: ast::Expression::Conditional { .. },
                ..
            }
        ));
        let inconnue = sparql::parse("SELECT * WHERE { ?x ?p ?v FILTER(FOO(?v)) }");
        assert!(inconnue.unwrap_err().to_string().contains("FOO"));
    }

    /// Un nom au préfixe inconnu ne désignait rien : la requête ne trouvait rien, sans erreur.
    #[test]
    fn un_prefixe_inconnu_est_une_erreur() {
        for requete in [
            "SELECT * WHERE { ?x foaf:name ?n }",
            "PREFIX foaf: <http://f/> SELECT * WHERE { ?x :name ?n }",
            "SELECT * WHERE { ?x ?p '1'^^xsd:integer }",
            "INSERT DATA { <http://e/a> ex:n 1 }",
        ] {
            let erreur = sparql::parse(requete).unwrap_err().to_string();
            assert!(erreur.contains("is not declared"), "{requete} : {erreur}");
        }
        let declares = "PREFIX : <http://e/> PREFIX foaf: <http://f/>
                        SELECT * WHERE { ?x foaf:name :n }";
        assert!(sparql::parse(declares).is_ok());
    }

    /// Un `FILTER` seul entre accolades ne porte que sur elles.
    #[test]
    fn un_groupe_dans_un_groupe_garde_ses_accolades() {
        for seul in [
            "FILTER(?v > 1)",
            "BIND(1 AS ?u)",
            "OPTIONAL { ?x :m ?w }",
            "MINUS { ?x :m ?w }",
        ] {
            let ast::GraphPattern::Group(elements) = motif(&format!("?x :n ?v {{ {seul} }}"))
            else {
                panic!("{seul}");
            };
            assert!(
                matches!(&elements[1], ast::GraphPattern::Group(dedans) if dedans.len() == 1),
                "{seul} : {elements:?}"
            );
        }
        assert!(matches!(motif("{ ?x :n ?v }"), ast::GraphPattern::Basic(_)));
    }

    /// `[ :p ?o ]` pose un triplet sur un nœud, partout où un nœud s'écrit.
    #[test]
    fn un_noeud_entre_crochets_porte_ses_triplets() {
        let ecrits = triplets("[ :p ?o ] . [ :q [ :r 1 ] ; :s 2 ] :t ?u . ?x :v [ ] , [ :w 3 ]");
        assert_eq!(ecrits.len(), 8);
        let predicats = |sujet: &ast::TripleTerm| {
            (ecrits.iter())
                .filter(|triplet| triplet.subject == *sujet)
                .map(|triplet| format!("{:?}", triplet.predicate))
                .collect::<Vec<_>>()
        };
        let combien: Vec<usize> = (ecrits.iter())
            .map(|triplet| predicats(&triplet.subject).len())
            .collect();
        // `:q`, `:s` et `:t` partent du même nœud, et `:v` deux fois de `?x`.
        assert_eq!(combien.iter().filter(|n| **n == 3).count(), 3, "{ecrits:?}");
        assert_eq!(combien.iter().filter(|n| **n == 2).count(), 2, "{ecrits:?}");
        assert_eq!(combien.iter().filter(|n| **n == 1).count(), 3, "{ecrits:?}");
        // Un nœud sans crochets ni liste demande un prédicat.
        assert!(sparql::parse("SELECT * WHERE { ?x }").is_err());
        assert!(sparql::parse("SELECT * WHERE { [ ] }").is_err());
    }

    #[test]
    fn un_nombre_garde_son_signe() {
        let nombre = |texte: &str| match &triplets(&format!("?x :n {texte}"))[0].object {
            ast::TripleTerm::Literal(litteral) => litteral.value.clone(),
            autre => panic!("{texte} : {autre:?}"),
        };
        for texte in ["-5", "+5", "-1.5", "+1.5", "-2e3", "7", ".5", "-.5", "+.5"] {
            assert_eq!(nombre(texte), texte);
        }
        // Un `+` séparé du nombre suit un chemin.
        for texte in ["?x :n+ 5", "?x :n + 5", "?x :n+ ?y", "?x :n+ .5"] {
            let chemin = &triplets(texte)[0].predicate;
            assert!(matches!(chemin, ast::PropertyPath::OneOrMore(_)), "{texte}");
        }
        // Une variable entre parenthèses a des lignes entre parenthèses.
        for (texte, lignes) in [
            ("VALUES ?v { -1 2 UNDEF }", 3),
            ("VALUES (?v) { (-1) (UNDEF) }", 2),
            ("VALUES (?v ?w) { (-1 'a') }", 1),
        ] {
            let ast::GraphPattern::InlineData(donnees) = motif(texte) else {
                panic!("{texte}");
            };
            assert_eq!(donnees.values.len(), lignes, "{texte}");
            assert!(
                format!("{:?}", donnees.values[0]).contains("\"-1\""),
                "{texte} : {donnees:?}"
            );
        }
    }

    #[test]
    fn having_reunit_toutes_les_contraintes() {
        let select = "SELECT ?x WHERE { ?x :n ?v } GROUP BY ?x HAVING";
        let ast::QueryForm::Select(requete) = lire(&format!(
            "{select} (COUNT(*) > 0) (COUNT(*) < 5) ORDER BY ?x LIMIT 1"
        )) else {
            panic!("un SELECT");
        };
        let suite = requete.solution_modifiers;
        assert_eq!(suite.limit, Some(1));
        assert_eq!(suite.order_by.unwrap().len(), 1);
        assert!(matches!(
            suite.having,
            Some(ast::Expression::Binary {
                operator: ast::BinaryOperator::And,
                ..
            })
        ));
        lire(&format!(
            "{select} BOUND(?x) EXISTS {{ ?x :m ?o }} OFFSET 1"
        ));
        lire(&format!(
            "SELECT * WHERE {{ {{ {select} (true) (false) }} }}"
        ));
        for suite in [
            "",
            "ORDER BY ?x",
            "(true) ()",
            "(true) HAVING (false)",
            "(true) ?x",
        ] {
            let requete = format!("PREFIX : <http://e/> {select} {suite}");
            assert!(sparql::parse(&requete).is_err(), "{requete}");
        }
    }

    #[test]
    fn having_garde_l_ordre_et_une_profondeur_logarithmique() {
        fn visiter(expr: &ast::Expression, feuilles: &mut Vec<String>) -> usize {
            match expr {
                ast::Expression::Binary {
                    left,
                    operator: ast::BinaryOperator::And,
                    right,
                } => 1 + visiter(left, feuilles).max(visiter(right, feuilles)),
                ast::Expression::Literal(lit) => {
                    feuilles.push(lit.value.clone());
                    0
                }
                _ => panic!("une contrainte ou une conjonction"),
            }
        }
        let nombres: Vec<_> = (0..257).map(|i| i.to_string()).collect();
        let conditions = nombres.join(") (");
        let ast::QueryForm::Select(requete) =
            lire(&format!("SELECT ?x WHERE {{}} HAVING ({conditions})"))
        else {
            panic!("un SELECT");
        };
        let mut feuilles = Vec::new();
        assert_eq!(
            visiter(&requete.solution_modifiers.having.unwrap(), &mut feuilles),
            9
        );
        assert_eq!(feuilles, nombres);
    }

    #[test]
    fn une_fonction_regroupe_et_range_sans_parentheses() {
        let ast::QueryForm::Select(select) = lire(
            "SELECT (COUNT(*) AS ?c) WHERE { ?x :n ?v } GROUP BY STR(?v) ?x ORDER BY STRLEN(?x) ?x",
        ) else {
            panic!("un SELECT");
        };
        let modificateurs = select.solution_modifiers;
        let cles = modificateurs.group_by.unwrap();
        assert!(matches!(
            &cles[0],
            ast::GroupCondition::BuiltInCall(_) | ast::GroupCondition::Expression { .. }
        ));
        assert_eq!(cles[1], ast::GroupCondition::Variable("x".to_string()));
        assert_eq!(modificateurs.order_by.unwrap().len(), 2);
    }

    /// `CONSTRUCT WHERE { … }` : le motif est aussi le gabarit.
    #[test]
    fn construct_where_a_son_motif_pour_gabarit() {
        let ast::QueryForm::Construct(construct) =
            lire("CONSTRUCT WHERE { ?x :n ?v . ?x :m ?w } LIMIT 5")
        else {
            panic!("un CONSTRUCT");
        };
        let ast::GraphPattern::Basic(motif) = construct.where_clause else {
            panic!("des triplets");
        };
        assert_eq!(construct.template, motif);
        assert_eq!(motif.len(), 2);
        assert_eq!(construct.solution_modifiers.limit, Some(5));
        let refusee = "CONSTRUCT WHERE { ?x ?p ?v FILTER(?v > 1) }";
        let erreur = sparql::parse(refusee).unwrap_err().to_string();
        assert!(erreur.contains("triples only"), "{erreur}");
    }
}
