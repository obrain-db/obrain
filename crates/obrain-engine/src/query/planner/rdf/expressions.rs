//! L'évaluation d'une expression SPARQL sur une ligne.
//!
//! `None` est à la fois une erreur de SPARQL et une variable sans valeur. Une expression en
//! erreur ne garde pas sa ligne dans un `FILTER`, et laisse sa variable sans valeur dans un
//! `BIND`. Seuls `||`, `&&`, `COALESCE`, `BOUND` et `IN` la rattrapent.
//!
//! Une expression se prépare une fois, avec le plan. Ce qu'elle demande et que ce module ne sait
//! pas faire est refusé là : un `FILTER` qui l'ignorait perdait toutes ses lignes, sans erreur.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use obrain_common::types::{Duration, Timestamp, TransactionId, Value};
use obrain_common::utils::error::{Error, QueryError, QueryErrorKind, Result};
use obrain_core::execution::DataChunk;
use obrain_core::execution::operators::{HashKey, Predicate};
use obrain_core::graph::rdf::{RdfStore, Term};
use parking_lot::Mutex;
#[cfg(feature = "regex")]
use regex::Regex;
#[cfg(all(feature = "regex-lite", not(feature = "regex")))]
use regex_lite::Regex;

use super::RdfPlanner;
use super::decimal::Decimal;
use super::termes::{Nature, Nombre, canonique, date, en_terme, heure};
use crate::query::plan::{BinaryOp, LogicalExpression, LogicalOperator, UnaryOp};
use crate::query::plan_rdf;
use crate::query::rdf_valeur::{self, XSD, hasard, noeud_neuf, uuid};

/// Une ligne : la valeur de la colonne d'un rang.
pub(super) type Ligne<'a> = &'a dyn Fn(usize) -> Option<Value>;

/// Une expression prête à être évaluée.
pub(super) enum Expression {
    /// Une variable que rien ne lie ici.
    Vide,
    Constante(Value),
    Colonne(usize),
    Binaire(Box<Self>, BinaryOp, Box<Self>),
    Non(Box<Self>),
    Oppose(Box<Self>),
    Dans(Box<Self>, Vec<Self>),
    /// `IF`, ou un `CASE` : la valeur de la première condition vraie.
    Selon(Vec<(Self, Self)>, Option<Box<Self>>),
    Appel {
        nom: String,
        args: Vec<Self>,
        /// Le motif d'un `REGEX` ou d'un `REPLACE`, s'il est écrit dans la requête.
        motif: Option<Regex>,
    },
    /// `EXISTS { … }`, dans une expression ou avec une condition qui lit la ligne.
    Existe(Box<Existe>),
}

impl Expression {
    /// Prépare `e` pour des lignes dont `colonnes` nomme les colonnes.
    ///
    /// # Errors
    ///
    /// `e` demande ce que ce module ne sait pas évaluer.
    pub(super) fn preparer(
        e: &LogicalExpression,
        colonnes: &[String],
        planificateur: &RdfPlanner,
    ) -> Result<Self> {
        use LogicalExpression as E;
        let preparer = |e: &E| Self::preparer(e, colonnes, planificateur);
        let encadree = |e: &E| preparer(e).map(Box::new);
        let colonne = |nom: &String| {
            let rang = colonnes.iter().position(|colonne| colonne == nom);
            Ok(rang.map_or(Self::Vide, Self::Colonne))
        };
        match e {
            E::Literal(Value::Null) => Ok(Self::Vide),
            E::Literal(valeur) => Ok(Self::Constante(valeur.clone())),
            E::Variable(nom) => colonne(nom),
            E::Binary {
                left,
                op: BinaryOp::In,
                right,
            } => {
                let E::List(elements) = &**right else {
                    return Err(refus("IN sans liste"));
                };
                let elements = elements.iter().map(preparer).collect::<Result<_>>()?;
                Ok(Self::Dans(encadree(left)?, elements))
            }
            E::Binary { left, op, right } if est_de_sparql(*op) => {
                Ok(Self::Binaire(encadree(left)?, *op, encadree(right)?))
            }
            E::Unary { op, operand } if *op == UnaryOp::Not => Ok(Self::Non(encadree(operand)?)),
            E::Unary { op, operand } if *op == UnaryOp::Neg => Ok(Self::Oppose(encadree(operand)?)),
            E::Case {
                operand: None,
                when_clauses,
                else_clause,
            } => {
                let cas = (when_clauses.iter())
                    .map(|(condition, valeur)| Ok((preparer(condition)?, preparer(valeur)?)))
                    .collect::<Result<_>>()?;
                Ok(Self::Selon(
                    cas,
                    else_clause.as_deref().map(encadree).transpose()?,
                ))
            }
            // La même heure pour toute la requête.
            E::FunctionCall { name, args, .. }
                if name.eq_ignore_ascii_case("NOW") && args.is_empty() =>
            {
                let maintenant = Value::Timestamp(planificateur.maintenant);
                Ok(Self::Constante(canonique(maintenant)))
            }
            E::FunctionCall { name, args, .. } => {
                Self::appel(name, args.iter().map(preparer).collect::<Result<_>>()?)
            }
            E::ExistsSubquery(plan) => Ok(Self::Existe(Box::new(Existe::new(
                plan,
                colonnes,
                planificateur,
            )?))),
            E::Parameter(nom) => Err(erreur(format!("le paramètre ${nom} n'a pas de valeur"))),
            _ => Err(refus("cette expression")),
        }
    }

    fn appel(ecrite: &str, args: Vec<Self>) -> Result<Self> {
        let nom = match ecrite.strip_prefix(XSD) {
            Some(type_) => format!("XSD:{type_}"),
            None => ecrite.to_uppercase(),
        };
        let Some((moins, plus)) = arite(&nom) else {
            return Err(erreur(format!("la fonction {ecrite} n'est pas connue")));
        };
        if !(moins..=plus).contains(&args.len()) {
            let nombre = args.len();
            return Err(erreur(format!(
                "{ecrite} ne prend pas {nombre} argument(s)"
            )));
        }
        let rang_des_options = match nom.as_str() {
            "REGEX" => 2,
            "REPLACE" => 3,
            _ => {
                return Ok(Self::Appel {
                    nom,
                    args,
                    motif: None,
                });
            }
        };
        let ecrit = |rang: usize| match args.get(rang) {
            Some(Self::Constante(valeur)) => texte_de(valeur).map(|(texte, _)| texte),
            None if rang == rang_des_options => Some(String::new()),
            _ => None,
        };
        let motif = match (ecrit(1), ecrit(rang_des_options)) {
            (Some(motif), Some(options)) => Some(regex(&motif, &options).ok_or_else(|| {
                erreur(format!(
                    "{nom} : le motif « {motif} » n'est pas une expression régulière"
                ))
            })?),
            _ => None,
        };
        Ok(Self::Appel { nom, args, motif })
    }

    /// Sa valeur sur une ligne.
    pub(super) fn valeur(&self, ligne: Ligne) -> Option<Value> {
        match self {
            Self::Vide => None,
            Self::Constante(valeur) => Some(valeur.clone()),
            Self::Colonne(rang) => ligne(*rang).filter(|valeur| *valeur != Value::Null),
            Self::Binaire(gauche, op, droite) => binaire(gauche, *op, droite, ligne),
            Self::Non(condition) => booleen(!condition.vraie(ligne)?),
            Self::Oppose(nombre) => oppose(Nature::de(&nombre.valeur(ligne)?)),
            // Vrai dès qu'un élément est égal ; sinon une erreur, si l'un en est une.
            Self::Dans(x, elements) => {
                let x = x.valeur(ligne)?;
                let mut sur = true;
                for element in elements {
                    let element = element.valeur(ligne);
                    match element.and_then(|e| Nature::de(&x).egale(Nature::de(&e))) {
                        Some(true) => return booleen(true),
                        Some(false) => {}
                        None => sur = false,
                    }
                }
                sur.then_some(Value::Bool(false))
            }
            // Une condition en erreur en est une.
            Self::Selon(cas, sinon) => {
                for (condition, valeur) in cas {
                    if condition.vraie(ligne)? {
                        return valeur.valeur(ligne);
                    }
                }
                sinon.as_ref()?.valeur(ligne)
            }
            Self::Appel { nom, args, motif } => appeler(nom, args, motif.as_ref(), ligne),
            Self::Existe(existe) => booleen(existe.vrai(ligne)),
        }
    }

    /// Sa valeur de vérité. `None` : une erreur.
    fn vraie(&self, ligne: Ligne) -> Option<bool> {
        Nature::de(&self.valeur(ligne)?).vrai()
    }

    /// Garde-t-elle cette ligne ?
    pub(super) fn garde(&self, ligne: Ligne) -> bool {
        self.vraie(ligne) == Some(true)
    }
}

impl Predicate for Expression {
    fn evaluate(&self, lot: &DataChunk, ligne: usize) -> bool {
        self.garde(&|rang| lot.column(rang)?.get_value(ligne))
    }
}

/// Une erreur de la requête.
pub(super) fn erreur(message: impl std::fmt::Display) -> Error {
    Error::Query(QueryError::new(
        QueryErrorKind::Semantic,
        format!("SPARQL : {message}"),
    ))
}

fn refus(quoi: &str) -> Error {
    erreur(format!("{quoi} : ce n'est pas pris en charge"))
}

/// Un `EXISTS { … }` joué pour chaque ligne, où les variables du motif prennent leur valeur.
pub(super) struct Existe {
    motif: LogicalOperator,
    /// Les variables du motif que la ligne porte, et leur colonne.
    de_la_ligne: Vec<(String, usize)>,
    store: Arc<RdfStore>,
    transaction: Option<TransactionId>,
    maintenant: Timestamp,
    /// Les réponses déjà calculées : deux lignes aux mêmes valeurs ont la même.
    connues: Mutex<HashMap<Vec<HashKey>, bool>>,
}

impl Existe {
    fn new(motif: &LogicalOperator, colonnes: &[String], du_plan: &RdfPlanner) -> Result<Self> {
        let citees = plan_rdf::lues(&LogicalExpression::ExistsSubquery(Box::new(motif.clone())));
        let de_la_ligne = (colonnes.iter().enumerate())
            .filter(|(_, nom)| citees.contains(*nom))
            .map(|(rang, nom)| (nom.clone(), rang))
            .collect();
        let existe = Self {
            motif: motif.clone(),
            de_la_ligne,
            store: Arc::clone(&du_plan.store),
            transaction: du_plan.transaction_id,
            maintenant: du_plan.maintenant,
            connues: Mutex::default(),
        };
        // Ce que ce motif a d'impossible se dit maintenant, pas à la première ligne.
        existe.planificateur().plan_operator(motif)?;
        Ok(existe)
    }

    fn planificateur(&self) -> RdfPlanner {
        let planificateur = RdfPlanner::new(Arc::clone(&self.store));
        RdfPlanner {
            maintenant: self.maintenant,
            ..planificateur.with_transaction_id(self.transaction)
        }
    }

    fn vrai(&self, ligne: Ligne) -> bool {
        let valeurs: HashMap<String, Value> = (self.de_la_ligne.iter())
            .filter_map(|(nom, rang)| Some((nom.clone(), ligne(*rang)?)))
            .filter(|(_, valeur)| *valeur != Value::Null)
            .collect();
        let cle: Vec<HashKey> = (self.de_la_ligne.iter())
            .map(|(nom, _)| valeurs.get(nom).map_or(HashKey::Null, HashKey::from_value))
            .collect();
        if let Some(connue) = self.connues.lock().get(&cle) {
            return *connue;
        }
        let mut motif = self.motif.clone();
        plan_rdf::fixer(&mut motif, &valeurs);
        let trouve = self.planificateur().a_une_solution(&motif);
        self.connues.lock().insert(cle, trouve);
        trouve
    }
}

/// SPARQL a-t-il cet opérateur ? `IN` se traite à part.
fn est_de_sparql(op: BinaryOp) -> bool {
    use BinaryOp as Op;
    let logique = matches!(op, Op::And | Op::Or);
    let compare = matches!(op, Op::Eq | Op::Ne | Op::Lt | Op::Le | Op::Gt | Op::Ge);
    logique || compare || matches!(op, Op::Add | Op::Sub | Op::Mul | Op::Div)
}

/// Combien d'arguments prend une fonction, au moins et au plus. `None` : elle est inconnue.
fn arite(nom: &str) -> Option<(usize, usize)> {
    Some(match nom {
        "RAND" | "UUID" | "STRUUID" | "BNODE" => (0, 0),
        "STR" | "LANG" | "DATATYPE" | "STRLEN" | "UCASE" | "LCASE" | "ENCODEFORURI" | "BOUND"
        | "ISIRI" | "ISBLANK" | "ISLITERAL" | "ISNUMERIC" | "IRI" | "ABS" | "CEIL" | "FLOOR"
        | "ROUND" | "YEAR" | "MONTH" | "DAY" | "HOURS" | "MINUTES" | "SECONDS" | "TIMEZONE"
        | "TZ" | "MD5" | "SHA1" | "SHA256" | "SHA384" | "SHA512" => (1, 1),
        "XSD:string" | "XSD:boolean" | "XSD:integer" | "XSD:decimal" | "XSD:double"
        | "XSD:float" | "XSD:dateTime" | "XSD:date" | "XSD:time" => (1, 1),
        "LANGMATCHES"
        | "STRSTARTS"
        | "STRENDS"
        | "CONTAINS"
        | "STRBEFORE"
        | "STRAFTER"
        | "STRDT"
        | "STRLANG"
        | "SAMETERM"
        | plan_rdf::IRI_BASE => (2, 2),
        "SUBSTR" | "REGEX" => (2, 3),
        "REPLACE" => (3, 4),
        "CONCAT" | "COALESCE" => (0, usize::MAX),
        _ => return None,
    })
}

fn booleen(b: bool) -> Option<Value> {
    Some(Value::Bool(b))
}

/// Un texte simple.
fn simple(texte: &str) -> Value {
    rdf_valeur::litteral(texte, None, None)
}

/// Le texte d'un littéral, et sa langue s'il en a une. D'un IRI, son texte ; d'un nœud anonyme,
/// rien.
fn texte_de(valeur: &Value) -> Option<(String, Option<String>)> {
    match en_terme(valeur)? {
        Term::Iri(iri) => Some((iri.as_str().to_string(), None)),
        Term::BlankNode(_) => None,
        Term::Literal(litteral) => Some((
            litteral.value().to_string(),
            litteral.language().map(ToString::to_string),
        )),
    }
}

/// SPARQL 1.1, §17.4.3.1. Un motif sans langue se cherche dans toute chaîne.
/// Un motif avec langue exige la même langue sur la chaîne de départ.
fn chercher(nom: &str, source: Nature<'_>, motif: Nature<'_>) -> Option<Value> {
    let (texte, langue) = match source {
        Nature::Texte(t) => (t, None),
        Nature::Langue(t, l) => (t, Some(l)),
        _ => return None,
    };
    let cherche = match motif {
        Nature::Texte(t) => t,
        Nature::Langue(t, l) if langue.is_some_and(|m| m.eq_ignore_ascii_case(l)) => t,
        _ => return None,
    };
    match nom {
        "STRSTARTS" => booleen(texte.starts_with(cherche)),
        "STRENDS" => booleen(texte.ends_with(cherche)),
        "CONTAINS" => booleen(texte.contains(cherche)),
        "STRBEFORE" | "STRAFTER" => {
            let Some((avant, apres)) = texte.split_once(cherche) else {
                return Some(simple(""));
            };
            let partie = if nom == "STRBEFORE" { avant } else { apres };
            Some(rdf_valeur::litteral(partie, None, langue))
        }
        _ => None,
    }
}

/// Le signe de `-9223372036854775809` fait partie du terme dans VALUES, mais
/// c'est un opérateur dans FILTER. Les deux écritures doivent rester égales.
fn oppose(nature: Nature<'_>) -> Option<Value> {
    let entier = |texte: &str| rdf_valeur::litteral(texte, Some(&format!("{XSD}integer")), None);
    if let Nature::GrandEntier(texte) = nature {
        let chiffres = texte.trim_start_matches(['+', '-', '0']);
        return Some(if texte.starts_with('-') {
            entier(chiffres)
        } else {
            entier(&format!("-{chiffres}"))
        });
    }
    Some(match nature.en_nombre()? {
        Nombre::Entier(i64::MIN) => entier(&i64::MIN.unsigned_abs().to_string()),
        Nombre::Entier(n) => Value::Int64(-n),
        Nombre::Decimal(d) => Nombre::Decimal(d.oppose()?).en_valeur(),
        Nombre::Reel(x) => Value::Float64(-x),
    })
}

/// Ce que vaut un côté d'une opération.
enum Operande {
    Valeur(Value),
    /// Le résultat d'un calcul. En faire une valeur écrirait un décimal, que l'opération relirait
    /// aussitôt : la moitié du temps d'un `FILTER(?v * 1.2 > 5000)`.
    Nombre(Nombre),
}

impl Operande {
    fn nature(&self) -> Nature<'_> {
        match self {
            Self::Valeur(valeur) => Nature::de(valeur),
            Self::Nombre(Nombre::Entier(n)) => Nature::Entier(*n),
            Self::Nombre(Nombre::Decimal(d)) => Nature::Decimal(*d),
            Self::Nombre(Nombre::Reel(x)) => Nature::Reel(*x),
        }
    }
}

fn operande(e: &Expression, ligne: Ligne) -> Option<Operande> {
    use BinaryOp as Op;
    match e {
        Expression::Binaire(gauche, op @ (Op::Add | Op::Sub | Op::Mul | Op::Div), droite) => {
            let (a, b) = (operande(gauche, ligne)?, operande(droite, ligne)?);
            calculer(*op, a.nature().en_nombre()?, b.nature().en_nombre()?).map(Operande::Nombre)
        }
        _ => e.valeur(ligne).map(Operande::Valeur),
    }
}

fn binaire(gauche: &Expression, op: BinaryOp, droite: &Expression, ligne: Ligne) -> Option<Value> {
    use BinaryOp as Op;
    // Un côté peut suffire, même si l'autre est en erreur.
    if let Op::And | Op::Or = op {
        let decisif = op == Op::Or;
        let a = gauche.vraie(ligne);
        if a == Some(decisif) {
            return booleen(decisif);
        }
        return match (a, droite.vraie(ligne)) {
            (_, Some(b)) if b == decisif => booleen(decisif),
            (Some(_), Some(_)) => booleen(!decisif),
            _ => None,
        };
    }
    let (a, b) = (operande(gauche, ligne)?, operande(droite, ligne)?);
    let natures = (a.nature(), b.nature());
    let ordre = |garde: fn(Ordering) -> bool| {
        (natures.0.comparer(natures.1)).map(|ordre| Value::Bool(garde(ordre)))
    };
    match op {
        Op::Eq => natures.0.egale(natures.1).map(Value::Bool),
        Op::Ne => (natures.0.egale(natures.1)).map(|egales| Value::Bool(!egales)),
        Op::Lt => ordre(Ordering::is_lt),
        Op::Le => ordre(Ordering::is_le),
        Op::Gt => ordre(Ordering::is_gt),
        Op::Ge => ordre(Ordering::is_ge),
        _ => calculer(op, natures.0.en_nombre()?, natures.1.en_nombre()?).map(Nombre::en_valeur),
    }
}

/// `a op b`, pour l'une des quatre opérations. Deux entiers restent entiers, sauf une division
/// qui ne tombe pas juste : elle rend un décimal. Un entier trop grand est une erreur, pas une
/// valeur approchée. Un décimal est exact, tant qu'il tient dans 38 chiffres ; un quotient sans
/// fin garde les chiffres d'un double. Dès qu'un double entre dans le calcul, c'en est un.
pub(super) fn calculer(op: BinaryOp, a: Nombre, b: Nombre) -> Option<Nombre> {
    use BinaryOp as Op;
    if let (Nombre::Entier(a), Nombre::Entier(b)) = (a, b) {
        let entier = match op {
            Op::Add => Some(a.checked_add(b)),
            Op::Sub => Some(a.checked_sub(b)),
            Op::Mul => Some(a.checked_mul(b)),
            _ if a.checked_rem(b) == Some(0) => Some(a.checked_div(b)),
            _ => None,
        };
        if let Some(entier) = entier {
            return entier.map(Nombre::Entier);
        }
    }
    let en_doubles = || {
        let (a, b) = (a.en_double(), b.en_double());
        match op {
            Op::Add => a + b,
            Op::Sub => a - b,
            Op::Mul => a * b,
            // Par zéro : `INF`, `-INF` ou `NaN`.
            _ => a / b,
        }
    };
    let (Some(x), Some(y)) = (a.exact(), b.exact()) else {
        return Some(Nombre::Reel(en_doubles()));
    };
    let exact = match op {
        Op::Add => x.plus(y),
        Op::Sub => y.oppose().and_then(|y| x.plus(y)),
        Op::Mul => x.fois(y),
        _ if y.est_nul() => return None,
        _ => x.divise_par(y),
    };
    (exact.or_else(|| Decimal::proche(en_doubles()))).map(Nombre::Decimal)
}

fn appeler(nom: &str, args: &[Expression], motif: Option<&Regex>, ligne: Ligne) -> Option<Value> {
    let valeur = |rang: usize| args.get(rang)?.valeur(ligne);
    let texte = |rang: usize| texte_de(&valeur(rang)?);
    // Un résultat garde la langue du texte dont il vient.
    let traduit = |change: &dyn Fn(&str) -> String| {
        let (texte, langue) = texte(0)?;
        Some(rdf_valeur::litteral(
            &change(&texte),
            None,
            langue.as_deref(),
        ))
    };
    let litteral = |valeur: &Value| match en_terme(valeur)? {
        Term::Literal(litteral) => Some(litteral),
        Term::Iri(_) | Term::BlankNode(_) => None,
    };
    let entier = |n: u32| Some(Value::Int64(n.into()));
    match nom {
        "BOUND" => booleen(valeur(0).is_some()),
        "COALESCE" => args.iter().find_map(|arg| arg.valeur(ligne)),
        "RAND" => Some(Value::Float64(
            (hasard() >> 11) as f64 / (1u64 << 53) as f64,
        )),
        "UUID" => Some(rdf_valeur::iri(&format!("urn:uuid:{}", uuid()))),
        "STRUUID" => Some(Value::from(uuid())),
        "BNODE" => Some(rdf_valeur::anonyme(&noeud_neuf())),

        // Les termes.
        "STR" | "XSD:string" => Some(simple(&texte(0)?.0)),
        "ISIRI" => booleen(en_terme(&valeur(0)?)?.is_iri()),
        "ISBLANK" => booleen(en_terme(&valeur(0)?)?.is_blank_node()),
        "ISLITERAL" => booleen(en_terme(&valeur(0)?)?.is_literal()),
        "ISNUMERIC" => booleen(Nature::de(&valeur(0)?).est_un_nombre()),
        "SAMETERM" => booleen(en_terme(&valeur(0)?)? == en_terme(&valeur(1)?)?),
        "LANG" => Some(Value::from(litteral(&valeur(0)?)?.language().unwrap_or(""))),
        "LANGMATCHES" => booleen(langue_correspond(&texte(0)?.0, &texte(1)?.0)),
        "DATATYPE" => Some(rdf_valeur::iri(litteral(&valeur(0)?)?.datatype())),
        "IRI" | plan_rdf::IRI_BASE => {
            let argument = valeur(0)?;
            match Nature::de(&argument) {
                Nature::Iri(_) => Some(argument),
                Nature::Texte(reference) => {
                    if let Some(Expression::Constante(Value::String(base))) = args.get(1) {
                        let iri = crate::query::translators::iri::resoudre(base, reference);
                        Some(rdf_valeur::iri(&iri))
                    } else {
                        Some(rdf_valeur::iri(reference))
                    }
                }
                _ => None,
            }
        }
        "STRDT" => {
            let Term::Iri(datatype) = en_terme(&valeur(1)?)? else {
                return None;
            };
            let (texte, langue) = texte(0)?;
            let typee = rdf_valeur::litteral(&texte, Some(datatype.as_str()), None);
            langue.is_none().then_some(typee)
        }
        "STRLANG" => {
            let ((texte, deja), (langue, _)) = (texte(0)?, texte(1)?);
            let dite = rdf_valeur::litteral(&texte, None, Some(&langue));
            (deja.is_none() && !langue.is_empty()).then_some(dite)
        }

        // Les textes.
        "STRLEN" => entier(u32::try_from(texte(0)?.0.chars().count()).ok()?),
        "UCASE" => traduit(&|texte| texte.to_uppercase()),
        "LCASE" => traduit(&|texte| texte.to_lowercase()),
        "ENCODEFORURI" => Some(Value::from(encoder(&texte(0)?.0))),
        "CONCAT" => {
            let textes = (0..args.len()).map(texte).collect::<Option<Vec<_>>>()?;
            // La langue de tous, s'ils ont la même.
            let langue = (textes.first()).and_then(|(_, langue)| langue.as_deref());
            let commune = langue.filter(|l| textes.iter().all(|(_, m)| m.as_deref() == Some(l)));
            let entier: String = textes.iter().map(|(texte, _)| texte.as_str()).collect();
            Some(rdf_valeur::litteral(&entier, None, commune))
        }
        "SUBSTR" => {
            let nombre = |rang| Some(Nature::de(&valeur(rang)?).en_nombre()?.en_double().round());
            let debut = nombre(1)?;
            let fin = match args.get(2) {
                Some(_) => debut + nombre(2)?,
                None => f64::INFINITY,
            };
            // Le premier caractère est au rang 1.
            traduit(&|texte| {
                (texte.chars().zip(1u32..))
                    .filter(|(_, rang)| (debut..fin).contains(&f64::from(*rang)))
                    .map(|(caractere, _)| caractere)
                    .collect()
            })
        }
        "STRSTARTS" | "STRENDS" | "CONTAINS" | "STRBEFORE" | "STRAFTER" => {
            chercher(nom, Nature::de(&valeur(0)?), Nature::de(&valeur(1)?))
        }
        "REGEX" | "REPLACE" => {
            let compile;
            let motif = match motif {
                Some(motif) => motif,
                None => {
                    let rang = if nom == "REGEX" { 2 } else { 3 };
                    let options = args
                        .get(rang)
                        .map_or(Some(String::new()), |_| Some(texte(rang)?.0))?;
                    compile = regex(&texte(1)?.0, &options)?;
                    &compile
                }
            };
            if nom == "REGEX" {
                return booleen(motif.is_match(&texte(0)?.0));
            }
            let par = groupes_cites(&texte(2)?.0);
            traduit(&|texte| motif.replace_all(texte, &*par).into_owned())
        }

        // Les nombres.
        "ABS" | "CEIL" | "FLOOR" | "ROUND" => {
            let argument = valeur(0)?;
            let nature = Nature::de(&argument);
            if let Nature::GrandEntier(texte) = nature {
                return if nom == "ABS" && texte.starts_with('-') {
                    oppose(nature)
                } else {
                    Some(argument)
                };
            }
            Some(match (nature.en_nombre()?, nom) {
                (Nombre::Entier(n), "ABS") if n < 0 => return oppose(nature),
                (Nombre::Entier(n), _) => Value::Int64(n),
                (Nombre::Decimal(d), nom) => {
                    let rendu = match nom {
                        "ABS" if d < Decimal::entier(0) => d.oppose()?,
                        "ABS" => d,
                        "CEIL" => d.plafond(),
                        "FLOOR" => d.plancher(),
                        _ => d.arrondi(),
                    };
                    Nombre::Decimal(rendu).en_valeur()
                }
                (Nombre::Reel(x), "ABS") => Value::Float64(x.abs()),
                (Nombre::Reel(x), "CEIL") => Value::Float64(x.ceil()),
                (Nombre::Reel(x), "FLOOR") => Value::Float64(x.floor()),
                // À égale distance, vers le haut.
                (Nombre::Reel(x), _) => Value::Float64((x + 0.5).floor()),
            })
        }

        // Les dates et les heures.
        "YEAR" => Some(Value::Int64(date(&valeur(0)?)?.year().into())),
        "MONTH" => entier(date(&valeur(0)?)?.month()),
        "DAY" => entier(date(&valeur(0)?)?.day()),
        "HOURS" => entier(heure(&valeur(0)?)?.hour()),
        "MINUTES" => entier(heure(&valeur(0)?)?.minute()),
        "SECONDS" => {
            let heure = heure(&valeur(0)?)?;
            if heure.nanosecond() == 0 {
                return entier(heure.second());
            }
            let nanos = i128::from(heure.second()) * 1_000_000_000 + i128::from(heure.nanosecond());
            Decimal::new(nanos, 9).map(|secondes| Nombre::Decimal(secondes).en_valeur())
        }
        "TIMEZONE" => {
            let decalage = heure(&valeur(0)?)?.offset_seconds()?;
            Some(Value::Duration(Duration::from_seconds(decalage.into())))
        }
        "TZ" => {
            let decalage = heure(&valeur(0)?)?.offset_seconds();
            Some(Value::from(decalage.map_or(String::new(), decalage_ecrit)))
        }

        // Les empreintes.
        "MD5" => Some(Value::from(format!("{:x}", md5::compute(texte(0)?.0)))),
        "SHA1" => Some(empreinte::<sha1::Sha1>(&texte(0)?.0)),
        "SHA256" => Some(empreinte::<sha2::Sha256>(&texte(0)?.0)),
        "SHA384" => Some(empreinte::<sha2::Sha384>(&texte(0)?.0)),
        "SHA512" => Some(empreinte::<sha2::Sha512>(&texte(0)?.0)),

        _ => convertir(nom.strip_prefix("XSD:")?, &valeur(0)?),
    }
}

/// `xsd:type(valeur)`.
fn convertir(type_: &str, valeur: &Value) -> Option<Value> {
    let nature = Nature::de(valeur);
    // Le texte d'un littéral sans langue, lu comme s'il était de ce type.
    let relu = || {
        let (texte, langue) = texte_de(valeur)?;
        let datatype = format!("{XSD}{type_}");
        let typee = rdf_valeur::litteral(texte.trim(), Some(&datatype), None);
        let lu = !matches!(Nature::de(&typee), Nature::Autre(..));
        (langue.is_none() && lu).then_some(typee)
    };
    match (type_, nature) {
        (_, Nature::Iri(_) | Nature::Anonyme(_) | Nature::Rien) => None,
        (
            "boolean",
            Nature::Entier(_)
            | Nature::GrandEntier(_)
            | Nature::Decimal(_)
            | Nature::Reel(_)
            | Nature::Booleen(_),
        ) => booleen(nature.vrai()?),
        ("integer", Nature::Booleen(b)) => Some(Value::Int64(b.into())),
        ("integer", Nature::Entier(n)) => Some(Value::Int64(n)),
        ("integer", Nature::Decimal(d)) => i64::try_from(d.tronque()).ok().map(Value::Int64),
        ("integer", Nature::Reel(x)) => {
            const BORNE: f64 = 9_223_372_036_854_775_808.0;
            ((-BORNE..BORNE).contains(&x)).then_some(Value::Int64(x as i64))
        }
        ("decimal" | "double" | "float", Nature::Booleen(b)) => {
            let texte = if b { "1" } else { "0" };
            Some(rdf_valeur::litteral(
                texte,
                Some(&format!("{XSD}{type_}")),
                None,
            ))
        }
        ("decimal", Nature::Decimal(_)) => Some(valeur.clone()),
        ("decimal", Nature::Reel(x)) if !x.is_finite() => None,
        (
            "decimal" | "double" | "float",
            Nature::Entier(_) | Nature::Decimal(_) | Nature::Reel(_),
        ) => {
            let nombre = nature.en_nombre()?.en_double().to_string();
            Some(rdf_valeur::litteral(
                &nombre,
                Some(&format!("{XSD}{type_}")),
                None,
            ))
        }
        ("date", Nature::Instant(_)) => {
            let jour = date(valeur)?;
            // Le jour garde le décalage de l'instant, que `Value::Date` ne sait pas dire.
            Some(match heure(valeur)?.offset_seconds() {
                Some(decalage) => rdf_valeur::litteral(
                    &format!("{jour}{}", decalage_ecrit(decalage)),
                    Some(&format!("{XSD}date")),
                    None,
                ),
                None => Value::Date(jour),
            })
        }
        ("time", Nature::Instant(_)) => Some(Value::Time(heure(valeur)?)),
        _ => relu(),
    }
}

/// L'expression régulière `motif`, avec les options `i`, `s`, `m`, `x` et `q` de SPARQL.
fn regex(motif: &str, options: &str) -> Option<Regex> {
    let mut drapeaux = String::new();
    let mut litteral = false;
    for option in options.chars() {
        match option {
            'i' | 's' | 'm' | 'x' => drapeaux.push(option),
            'q' => litteral = true,
            _ => return None,
        }
    }
    let motif = if litteral {
        echapper(motif)
    } else {
        motif.to_string()
    };
    match drapeaux.as_str() {
        "" => Regex::new(&motif).ok(),
        drapeaux => Regex::new(&format!("(?{drapeaux}){motif}")).ok(),
    }
}

fn echapper(texte: &str) -> String {
    let mut echappe = String::with_capacity(texte.len());
    for caractere in texte.chars() {
        if r".+*?^${}()|[]\#&-~ ".contains(caractere) {
            echappe.push('\\');
        }
        echappe.push(caractere);
    }
    echappe
}

/// Le remplacement d'un `REPLACE` : `$1` y cite un groupe, `\$` est un dollar.
fn groupes_cites(par: &str) -> String {
    let mut ecrit = String::with_capacity(par.len());
    let mut caracteres = par.chars().peekable();
    while let Some(caractere) = caracteres.next() {
        match caractere {
            '\\' => match caracteres.next() {
                Some('$') => ecrit.push_str("$$"),
                suivant => ecrit.push(suivant.unwrap_or('\\')),
            },
            '$' => {
                let mut groupe = String::new();
                while let Some(chiffre) = caracteres.next_if(char::is_ascii_digit) {
                    groupe.push(chiffre);
                }
                // Entre accolades : `$1er` cite le groupe 1, pas un groupe « 1er ».
                match groupe.as_str() {
                    "" => ecrit.push_str("$$"),
                    groupe => ecrit.extend(["${", groupe, "}"]),
                }
            }
            _ => ecrit.push(caractere),
        }
    }
    ecrit
}

/// Une langue correspond à `*`, à elle-même, et à ce qui la commence (`fr` pour `fr-BE`).
fn langue_correspond(langue: &str, plage: &str) -> bool {
    if plage == "*" {
        return !langue.is_empty();
    }
    (langue.get(..plage.len())).is_some_and(|debut| debut.eq_ignore_ascii_case(plage))
        && (langue.len() == plage.len() || langue[plage.len()..].starts_with('-'))
}

/// Tout octet qu'un URI ne porte pas tel quel, en `%XX`.
fn encoder(texte: &str) -> String {
    use std::fmt::Write as _;
    (texte.bytes()).fold(String::new(), |mut uri, octet| {
        if octet.is_ascii_alphanumeric() || b"-_.~".contains(&octet) {
            uri.push(char::from(octet));
        } else {
            let _ = write!(uri, "%{octet:02X}");
        }
        uri
    })
}

/// L'empreinte d'un texte, en hexadécimal. `sha1` et `sha2` 0.11 rendent des octets.
fn empreinte<D: sha2::Digest>(texte: &str) -> Value {
    use std::fmt::Write as _;
    let octets = D::digest(texte.as_bytes());
    let hexa = (octets.iter()).fold(String::new(), |mut hexa, octet| {
        let _ = write!(hexa, "{octet:02x}");
        hexa
    });
    Value::from(hexa)
}

/// Un décalage horaire : `Z`, `+02:00`.
fn decalage_ecrit(secondes: i32) -> String {
    if secondes == 0 {
        return "Z".to_string();
    }
    let signe = if secondes < 0 { '-' } else { '+' };
    let minutes = secondes.unsigned_abs() / 60;
    format!("{signe}{:02}:{:02}", minutes / 60, minutes % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Ce que ce module ne sait pas évaluer est refusé avec le plan, avant la première ligne.
    #[test]
    fn une_expression_inconnue_est_refusee() {
        use LogicalExpression as E;
        let x = || Box::new(E::Variable("x".to_string()));
        let binaire = |op| E::Binary {
            left: x(),
            op,
            right: x(),
        };
        let unaire = |op| E::Unary { op, operand: x() };
        let planificateur = RdfPlanner::new(Arc::new(RdfStore::new()));
        let preparer = |e: &E| Expression::preparer(e, &["x".to_string()], &planificateur);
        for connue in [binaire(BinaryOp::Add), unaire(UnaryOp::Not), *x()] {
            assert!(preparer(&connue).is_ok(), "{connue:?}");
        }
        for (inconnue, dite) in [
            (binaire(BinaryOp::Like), "cette expression"),
            (binaire(BinaryOp::In), "IN sans liste"),
            (unaire(UnaryOp::IsNull), "cette expression"),
            (E::List(vec![*x()]), "cette expression"),
            (E::Parameter("p".to_string()), "$p n'a pas de valeur"),
        ] {
            let Err(erreur) = preparer(&inconnue) else {
                panic!("{inconnue:?} est acceptée");
            };
            assert!(erreur.to_string().contains(dite), "{erreur}");
        }
    }

    #[test]
    fn un_calcul_reste_exact_ou_echoue() {
        use Nombre::{Entier, Reel};
        let decimal = |texte| Nombre::Decimal(Decimal::lire(texte).unwrap());
        for (op, a, b, attendu) in [
            (BinaryOp::Add, Entier(2), Entier(3), Some(Entier(5))),
            (BinaryOp::Sub, Entier(2), Reel(0.5), Some(Reel(1.5))),
            (BinaryOp::Mul, Reel(0.5), Entier(4), Some(Reel(2.0))),
            (BinaryOp::Div, Entier(6), Entier(2), Some(Entier(3))),
            (BinaryOp::Div, Entier(7), Entier(2), Some(decimal("3.5"))),
            (
                BinaryOp::Div,
                Entier(1),
                Entier(3),
                Some(decimal("0.3333333333333333")),
            ),
            (
                BinaryOp::Add,
                decimal("0.1"),
                decimal("0.2"),
                Some(decimal("0.3")),
            ),
            (
                BinaryOp::Sub,
                Entier(1),
                decimal("0.9"),
                Some(decimal("0.1")),
            ),
            (BinaryOp::Mul, decimal("0.5"), Reel(3.0), Some(Reel(1.5))),
            (BinaryOp::Div, decimal("1.5"), Entier(0), None),
            (
                BinaryOp::Div,
                Entier(1),
                Reel(0.0),
                Some(Reel(f64::INFINITY)),
            ),
            (BinaryOp::Div, Entier(7), Entier(0), None),
            (
                BinaryOp::Div,
                Reel(-7.0),
                Reel(0.0),
                Some(Reel(f64::NEG_INFINITY)),
            ),
            (BinaryOp::Add, Entier(i64::MAX), Entier(1), None),
            (BinaryOp::Sub, Entier(i64::MIN), Entier(1), None),
            (BinaryOp::Mul, Entier(i64::MAX), Entier(2), None),
        ] {
            assert_eq!(calculer(op, a, b), attendu, "{a:?} {op:?} {b:?}");
        }
    }
}
